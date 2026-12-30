//! Runs yt-dlp and turns its output into events. No UI code here.
use crate::tools::{self, Tools};
use std::{
    fs,
    hash::{BuildHasher, RandomState},
    io::{BufRead, BufReader, Read},
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::{ChildStderr, Command, Stdio},
    sync::{
        Condvar, Mutex,
        atomic::{AtomicBool, AtomicI32, Ordering::SeqCst},
        mpsc,
    },
    time::{Duration, Instant},
};

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Kind {
    Audio,
    Video,
}

pub enum Event {
    Status(String),
    Title(String),
    /// Percent if known, plus a readable line.
    Progress(Option<f64>, String),
    Done(Vec<PathBuf>, String),
    Failed(String),
    Cancelled,
}

#[derive(Default)]
pub struct Handle {
    cancelled: AtomicBool,
    group: AtomicI32,
    converter: AtomicI32,
}

unsafe extern "C" {
    fn kill(pid: i32, sig: i32) -> i32;
}

impl Handle {
    pub fn cancel(&self) {
        self.cancelled.store(true, SeqCst);
        for group in [&self.group, &self.converter] {
            let group = group.load(SeqCst);
            if group > 0 {
                // yt-dlp leads its own process group, so this also stops ffmpeg.
                unsafe { kill(-group, 15) };
            }
        }
    }
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(SeqCst)
    }
}

/// A private work folder, named after this process so copies don't collide.
pub fn scratch(n: usize) -> PathBuf {
    tools::home().join(format!("tmp/{}-{n}", std::process::id()))
}

/// Deletes work files left behind by processes that no longer exist:
/// "tmp/<pid>-…", "bin/new-<pid>-…" and "bin/broken-<pid>".
pub fn clean_leftovers() {
    for (dir, prefixes) in [("tmp", &[""][..]), ("bin", &["new-", "broken-"][..])] {
        for entry in fs::read_dir(tools::home().join(dir)).into_iter().flatten().flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let rest = prefixes.iter().find_map(|p| name.strip_prefix(p));
            let pid = rest.and_then(|r| r.split('-').next()?.parse::<i32>().ok()).filter(|p| *p > 0);
            if pid.is_some_and(|p| unsafe { kill(p, 0) } != 0) {
                let path = entry.path();
                let _ = if path.is_dir() { fs::remove_dir_all(path) } else { fs::remove_file(path) };
            }
        }
    }
}

const MAX_RUNNING: usize = 3;
static RUNNING: Mutex<usize> = Mutex::new(0);
static FREED: Condvar = Condvar::new();

struct Slot;
impl Slot {
    fn wait(handle: &Handle) -> Option<Slot> {
        let mut n = RUNNING.lock().unwrap();
        while *n >= MAX_RUNNING {
            if handle.is_cancelled() {
                return None;
            }
            n = FREED.wait_timeout(n, Duration::from_millis(300)).unwrap().0;
        }
        *n += 1;
        Some(Slot)
    }
}
impl Drop for Slot {
    fn drop(&mut self) {
        *RUNNING.lock().unwrap() -= 1;
        FREED.notify_one();
    }
}

/// Downloads `url` into `dest`. Blocks; ends with Done, Failed or Cancelled.
/// `work` is a private scratch folder, so existing files are never touched.
pub fn run(url: &str, kind: Kind, work: &Path, dest: &Path, handle: &Handle, emit: &dyn Fn(Event)) {
    emit(Event::Status("Waiting…".into()));
    let result = match Slot::wait(handle) {
        Some(_slot) => with_retry(url, kind, work, dest, handle, emit),
        None => Err(String::new()),
    };
    let _ = fs::remove_dir_all(work);
    emit(match result {
        Ok((files, detail)) => Event::Done(files, detail),
        Err(_) if handle.is_cancelled() => Event::Cancelled,
        Err(reason) => Event::Failed(reason),
    });
}

type Outcome = Result<(Vec<PathBuf>, String), String>;

fn with_retry(url: &str, kind: Kind, work: &Path, dest: &Path, handle: &Handle, emit: &dyn Fn(Event)) -> Outcome {
    fs::create_dir_all(work).map_err(|e| format!("Can't create {}: {e}", work.display()))?;
    let run = |tools: &Tools| attempt(tools, url, kind, work, dest, handle, emit);
    let used = unless_cancelled(handle, emit, |status| tools::ensure(status))??;
    let first = run(&used);
    let Err(reason) = &first else { return first };
    if handle.is_cancelled() || reason.contains("Private video") {
        return first;
    }
    // Sites change often: get newer tools if there are any, then try again.
    emit(Event::Status("Failed, checking for tool updates…".into()));
    let previous = used.previous();
    let healed = unless_cancelled(handle, emit, move |status| tools::heal(&used, status))?;
    let flaky = ["403", "429", "timed out", "reset", "fragment", "IncompleteRead", "HTTP Error 5"];
    let next = if healed || flaky.iter().any(|f| reason.contains(f)) {
        Some(unless_cancelled(handle, emit, |status| tools::ensure(status))??)
    } else {
        // Nothing newer: the update itself may be what broke this site.
        previous
    };
    let Some(next) = next else { return first };
    emit(Event::Status("Trying again…".into()));
    let second = run(&next);
    if second.is_err() && !healed { first } else { second }
}

/// Runs tool setup on its own thread, so Cancel works at once. The setup
/// itself carries on in the background, ready for the next download.
fn unless_cancelled<T: Send + 'static>(
    handle: &Handle,
    emit: &dyn Fn(Event),
    job: impl FnOnce(&dyn Fn(&str)) -> T + Send + 'static,
) -> Result<T, String> {
    let (send, receive) = mpsc::channel();
    std::thread::spawn(move || {
        let result = job(&|s| drop(send.send(Err(s.to_string()))));
        let _ = send.send(Ok(result));
    });
    while !handle.is_cancelled() {
        match receive.recv_timeout(Duration::from_millis(200)) {
            Ok(Ok(result)) => return Ok(result),
            Ok(Err(status)) => emit(Event::Status(status)),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(_) => return Err("Tool setup stopped unexpectedly".into()),
        }
    }
    Err(String::new())
}

fn attempt(tools: &Tools, url: &str, kind: Kind, work: &Path, dest: &Path, handle: &Handle, emit: &dyn Fn(Event)) -> Outcome {
    emit(Event::Status("Reading link…".into()));
    // yt-dlp's log shares this stream and repeats text from links and pages, so
    // only lines with a tag they can't guess are ours.
    let tag = format!("{:016x}-", RandomState::new().hash_one(0));
    let mut cmd = Command::new(&tools.ytdlp);
    cmd.args(["--ignore-config", "--no-plugin-dirs", "--no-playlist", "--newline", "--no-quiet", "--progress", "--color", "never"])
        .args(["--encoding", "utf-8", "--retries", "10", "--fragment-retries", "10", "--extractor-retries", "3"])
        // A missing piece must be an error, not a silently damaged file.
        .args(["--abort-on-unavailable-fragments", "--socket-timeout", "20", "-N", "4", "--embed-metadata"])
        .arg("--js-runtimes")
        .arg(format!("deno:{}", tools.deno.display()))
        .arg("--ffmpeg-location")
        .arg(&tools.ffmpeg_dir)
        .arg("-P")
        .arg(work)
        .args(["-o", "%(playlist_index&{} - |)s%(title).150B.%(ext)s"])
        .args(["--progress-template", &format!("download:{tag}DL\t%(progress.downloaded_bytes)s\t%(progress.total_bytes)s\t%(progress.total_bytes_estimate)s\t%(progress.speed)s\t%(progress.eta)s\t%(info.vcodec)s\t%(info.playlist_index)s\t%(info.n_entries)s")])
        .args(["--progress-template", &format!("postprocess:{tag}PP")])
        .args(["--print", &format!("before_dl:{tag}TI\t%(title)s")])
        .args(["--print", &format!("after_move:{tag}OK\t%(width)s\t%(height)s\t%(vcodec)s\t%(acodec)s\t%(abr,tbr)s\t%(filepath)s")]);
    match kind {
        Kind::Video => cmd.args(["-f", VIDEO]).args(["--merge-output-format", "mp4"]),
        Kind::Audio => cmd.args(["-f", audio_format(url)]),
    };
    cmd.arg("--").arg(url);
    cmd.env("PYTHONUTF8", "1").current_dir(work);
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).process_group(0);

    let mut child = cmd.spawn().map_err(|e| format!("Couldn't start yt-dlp: {e}"))?;
    handle.group.store(child.id() as i32, SeqCst);
    if handle.is_cancelled() {
        handle.cancel(); // Cancelled between the check and the spawn.
    }
    let errors = drain(child.stderr.take().unwrap());

    let (mut files, mut detail, mut move_error) = (Vec::new(), String::new(), None);
    let mut last = Instant::now() - Duration::from_secs(1);
    for line in BufReader::new(child.stdout.take().unwrap()).split(b'\n').map_while(Result::ok) {
        let line = String::from_utf8_lossy(&line);
        let Some(line) = line.trim_end().strip_prefix(tag.as_str()) else { continue };
        let f: Vec<&str> = line.split('\t').collect();
        match f[0] {
            "TI" if f.len() > 1 => emit(Event::Title(f[1..].join(" "))),
            "DL" if f.len() > 8 && last.elapsed().as_millis() > 100 => {
                last = Instant::now();
                let (percent, text) = progress(&f);
                emit(Event::Progress(percent, text));
            }
            "PP" => emit(Event::Status("Finishing…".into())),
            "OK" if f.len() > 6 => {
                // Files are moved from here, so never accept one from elsewhere.
                let found = PathBuf::from(f[6..].join("\t")).canonicalize();
                let (Ok(mut file), Ok(root)) = (found, work.canonicalize()) else {
                    move_error = Some("The downloaded file has gone missing".into());
                    continue;
                };
                if !file.starts_with(&root) {
                    move_error = Some("yt-dlp reported a file outside the work folder".into());
                    continue;
                }
                let note;
                match make_easy(&file, kind, &tools.ffmpeg_dir, handle, emit) {
                    Ok((path, n)) => (file, note) = (path, n),
                    Err(_) if handle.is_cancelled() => continue,
                    Err(e) => note = format!(" · kept as downloaded, converting failed: {e}"),
                }
                match deliver(&file, dest) {
                    Ok(path) => {
                        detail = describe(kind, &f, &path, &note);
                        files.push(path);
                    }
                    // Never lose a finished download: keep it somewhere safe.
                    Err(e) => match deliver(&file, &tools::home().join("unsaved")) {
                        Ok(path) => {
                            move_error = Some(format!("{e}. Kept in {}", path.parent().unwrap().display()));
                            files.push(path);
                        }
                        Err(_) => move_error = Some(e),
                    },
                }
            }
            _ => {}
        }
    }
    let exit = child.wait();
    handle.group.store(0, SeqCst);
    let errors = errors.join().unwrap_or_default();
    if handle.is_cancelled() {
        return if files.is_empty() { Err(String::new()) } else { Ok((files.clone(), format!("Cancelled after {} saved", files.len()))) };
    }
    if let (Some(e), false) = (&move_error, files.is_empty()) {
        return Ok((files, e.clone()));
    }
    let ok = exit.is_ok_and(|s| s.success()) && move_error.is_none();
    if files.is_empty() || !ok {
        let reason = move_error.unwrap_or_else(|| explain(&errors, kind));
        if files.is_empty() {
            return Err(reason);
        }
        // Part of a playlist worked: keep that and say what didn't.
        return Ok((files.clone(), format!("{} saved, but some failed: {reason}", files.len())));
    }
    if files.len() > 1 {
        detail = format!("{} files", files.len());
    }
    if errors.contains("Original download format is only available for registered users") {
        detail += " · the uploader's original file needs a SoundCloud login";
    }
    Ok((files, detail))
}

/// Collects error output on its own thread, so a full pipe can't block.
fn drain(mut pipe: ChildStderr) -> std::thread::JoinHandle<String> {
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = pipe.read_to_end(&mut buf);
        String::from_utf8_lossy(&buf).into_owned()
    })
}

/// Best picture plus best sound, else the best file that has both, else a
/// silent video. TikTok labels its watermarked copy, so that one is excluded.
const VIDEO: &str = "bv*[format_note!*=?watermark]+ba/b[vcodec!=?none][format_note!*=?watermark]/bv*[format_note!*=?watermark]";

/// TikTok's separate audio entry is the linked sound, which may not match the
/// video, so take the sound from the video itself there.
fn audio_format(url: &str) -> &'static str {
    if url.contains("tiktok.com") { "b[format_note!*=?watermark]/ba" } else { "ba/b" }
}

fn num(s: &str) -> Option<f64> {
    s.parse().ok()
}

fn progress(f: &[&str]) -> (Option<f64>, String) {
    let mb = |b: f64| format!("{:.1} MB", b / 1e6);
    let done = num(f[1]).unwrap_or(0.0);
    let total = num(f[2]).or(num(f[3])).filter(|t| *t > 0.0);
    let percent = total.map(|t| (done / t * 100.0).min(100.0));
    let mut text = match (percent, total) {
        (Some(p), Some(t)) => format!("{p:.0}% of {}", mb(t)),
        _ => mb(done),
    };
    if let Some(speed) = num(f[4]) {
        text += &format!(" · {}/s", mb(speed));
    }
    if let Some(eta) = num(f[5]) {
        text += &format!(" · {}:{:02} left", eta as u64 / 60, eta as u64 % 60);
    }
    text += if f[6] == "none" { " · audio" } else { " · video" };
    if let (Some(i), Some(n)) = (num(f[7]), num(f[8])) {
        text += &format!(" · item {i} of {n}");
    }
    (percent, text)
}

fn describe(kind: Kind, f: &[&str], path: &Path, note: &str) -> String {
    let ext = path.extension().unwrap_or_default().to_string_lossy().to_uppercase();
    let codec = |c: &str| {
        let short = c.split('.').next().unwrap_or(c);
        match short {
            "av01" => "AV1",
            "avc1" | "h264" => "H.264",
            "hvc1" | "hev1" | "h265" => "H.265",
            "mp4a" | "aac" => "AAC",
            other => other,
        }
        .to_string()
    };
    let mut parts = Vec::new();
    if kind == Kind::Video {
        if let (Some(w), Some(h)) = (num(f[1]), num(f[2])) {
            parts.push(format!("{w}×{h}"));
        }
    }
    let name = if kind == Kind::Video { f[3] } else { f[4] };
    // After a conversion the note says what it was; the old codec is gone.
    if note.is_empty() && name != "NA" && name != "none" {
        parts.push(codec(name));
        if let (Kind::Audio, "none", Some(rate)) = (kind, f[3], num(f[5])) {
            parts.push(format!("{rate:.0} kbps"));
        }
    }
    parts.push(ext);
    parts.join(" · ") + note
}

/// Turns a download into a file that opens anywhere on a Mac: MP4 for video;
/// WAV (lossless sources), M4A or MP3 for audio. Streams that are already fine
/// are copied untouched. Returns the file and a note for the user.
fn make_easy(file: &Path, kind: Kind, ffmpeg_dir: &Path, handle: &Handle, emit: &dyn Fn(Event)) -> Result<(PathBuf, String), String> {
    let out = Command::new(ffmpeg_dir.join("ffprobe"))
        .args(["-v", "error", "-of", "compact=p=0", "-show_entries"])
        .arg("stream=codec_type,codec_name,codec_tag_string,sample_fmt:format=duration")
        .arg(file)
        .output();
    let info = out.map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default();
    // One line per stream, as "key=value|key=value".
    let field = |line: &str, key: &str| line.split('|').find_map(|p| p.strip_prefix(key)?.strip_prefix('=')).unwrap_or("").to_string();
    let stream = |kind: &str| info.lines().find(|l| field(l, "codec_type") == kind).unwrap_or("");
    let (a, v) = (stream("audio"), if kind == Kind::Video { stream("video") } else { "" });
    let (audio, video) = (field(a, "codec_name"), field(v, "codec_name"));
    if audio.is_empty() && video.is_empty() {
        return Err("no playable stream found".into());
    }
    let hevc_tag = ["-tag:v", "hvc1"]; // QuickTime refuses the other HEVC tag.
    let (ext, codecs, reencoded) = if kind == Kind::Video {
        let keep_video = ["h264", "hevc", "av1"].contains(&video.as_str());
        let keep_audio = ["", "aac", "opus", "mp3", "ac3", "eac3", "alac"].contains(&audio.as_str());
        let mut codecs = vec!["-map", "0:v:0", "-map", "0:a:0?", "-movflags", "+faststart"];
        // The Mac's hardware encoder, set high enough that the loss is hard to see.
        codecs.extend(if keep_video { &["-c:v", "copy"][..] } else { &["-c:v", "hevc_videotoolbox", "-q:v", "70"] });
        if video == "hevc" || !keep_video {
            codecs.extend(hevc_tag);
        }
        codecs.extend(if keep_audio { &["-c:a", "copy"][..] } else { &["-c:a", "aac", "-b:a", "256k"] });
        ("mp4", codecs, if !keep_video { Some((&video, "H.265")) } else if !keep_audio { Some((&audio, "AAC sound")) } else { None })
    } else {
        let mut codecs = vec!["-map", "0:a:0"];
        let lossless = audio.starts_with("pcm_") || ["flac", "alac"].contains(&audio.as_str());
        let (ext, codec, reencoded) = if audio == "aac" || audio == "mp3" {
            (if audio == "mp3" { "mp3" } else { "m4a" }, &["-c:a", "copy"][..], None)
        } else if lossless {
            let deep = !["s16", "s16p", "u8"].contains(&field(a, "sample_fmt").as_str());
            ("wav", if deep { &["-c:a", "pcm_s24le"][..] } else { &["-c:a", "pcm_s16le"] }, Some((&audio, "WAV")))
        } else {
            ("mp3", &["-c:a", "libmp3lame", "-b:a", "320k"][..], Some((&audio, "320 kbps MP3")))
        };
        codecs.extend(codec);
        (ext, codecs, reencoded)
    };
    let same_type = file.extension().is_some_and(|e| e == ext);
    let bad_tag = video == "hevc" && field(v, "codec_tag_string") == "hev1";
    if same_type && !bad_tag && (reencoded.is_none() || ext == "wav") {
        return Ok((file.to_path_buf(), String::new()));
    }

    emit(Event::Status("Converting…".into()));
    let duration = info.lines().find_map(|l| num(&field(l, "duration"))).filter(|d| *d > 0.0);
    let folder = file.with_extension("converted");
    fs::create_dir_all(&folder).map_err(|e| e.to_string())?;
    // Swap only the extension: titles can contain dots.
    let out = folder.join(format!("{}.{ext}", file.file_stem().unwrap_or_default().to_string_lossy()));
    let mut child = Command::new(ffmpeg_dir.join("ffmpeg"))
        .args(["-nostdin", "-v", "error", "-progress", "pipe:1", "-y", "-i"])
        .arg(file)
        .args(codecs)
        .arg(&out)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()
        .map_err(|e| e.to_string())?;
    handle.converter.store(child.id() as i32, SeqCst);
    if handle.is_cancelled() {
        handle.cancel();
    }
    let errors = drain(child.stderr.take().unwrap());
    for line in BufReader::new(child.stdout.take().unwrap()).lines().map_while(Result::ok) {
        if let (Some(us), Some(total)) = (line.strip_prefix("out_time_us=").and_then(num), duration) {
            let percent = (us / 1e4 / total).clamp(0.0, 100.0);
            emit(Event::Progress(Some(percent), format!("Converting · {percent:.0}%")));
        }
    }
    let ok = child.wait().is_ok_and(|s| s.success());
    handle.converter.store(0, SeqCst);
    let errors = errors.join().unwrap_or_default();
    if !ok {
        return Err(errors.lines().last().unwrap_or("ffmpeg stopped").to_string());
    }
    let note = reencoded.map(|(from, to)| format!(" · {from} converted to {to}")).unwrap_or_default();
    Ok((out, note))
}

/// Moves a finished file into `dest`, adding a number if the name is taken.
fn deliver(from: &Path, dest: &Path) -> Result<PathBuf, String> {
    let fail = |e: std::io::Error| format!("Downloaded, but couldn't save to {}: {e}", dest.display());
    fs::create_dir_all(dest).map_err(fail)?;
    let stem = from.file_stem().unwrap_or_default().to_string_lossy();
    let ext = from.extension().unwrap_or_default().to_string_lossy();
    for n in 1.. {
        let name = if n == 1 { format!("{stem}.{ext}") } else { format!("{stem} ({n}).{ext}") };
        let to = dest.join(name);
        // Reserve the name first so parallel downloads can't overwrite each other.
        match fs::File::create_new(&to) {
            Ok(_) => {
                if fs::rename(from, &to).is_err() {
                    if let Err(e) = fs::copy(from, &to) {
                        let _ = fs::remove_file(&to);
                        return Err(fail(e));
                    }
                }
                return Ok(to);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(fail(e)),
        }
    }
    unreachable!()
}

/// Picks the real reason out of yt-dlp's error output.
fn explain(stderr: &str, kind: Kind) -> String {
    let lines = || stderr.lines().map(str::trim).filter(|l| !l.is_empty());
    let Some(line) = lines().rfind(|l| l.starts_with("ERROR:")).or(lines().last()) else {
        return "yt-dlp stopped without giving a reason".into();
    };
    if kind == Kind::Video && line.contains("Requested format is not available") {
        return "No video at this link. Drop it on Audio instead.".into();
    }
    let mut s = line.trim_start_matches("ERROR:").trim();
    if s.starts_with('[') {
        // "[site] id: reason"
        s = s.split_once(": ").map_or(s, |(_, rest)| rest);
    }
    for noise in ["; please report this issue", " (caused by", ". Use --cookies", " Use --cookies", "; Confirm you are on"] {
        s = s.split(noise).next().unwrap_or(s);
    }
    s.trim().to_string()
}

/// Finds links in dropped or pasted text, ignoring everything around them.
pub fn links(text: &str) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    for word in text.split_whitespace() {
        let lower = word.to_ascii_lowercase();
        let link = if lower.starts_with("http://") || lower.starts_with("https://") {
            word.to_string()
        } else if word.split_once('/').is_some_and(|(host, _)| host.contains('.') && host.chars().all(|c| c.is_ascii_alphanumeric() || ".-".contains(c)) && !host.starts_with(['.', '-'])) {
            format!("https://{word}")
        } else {
            continue;
        };
        if !found.contains(&link) {
            found.push(link);
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_links() {
        assert_eq!(links("look https://a.com/x?y=1 and\nsoundcloud.com/a/b https://a.com/x?y=1"), ["https://a.com/x?y=1", "https://soundcloud.com/a/b"]);
        assert!(links("just words, and/or ../path --exec").is_empty());
    }

    #[test]
    fn explains_errors() {
        let e = "WARNING: x\nERROR: [youtube] abc: Private video. Use --cookies-from-browser or so\n";
        assert_eq!(explain(e, Kind::Audio), "Private video");
        assert_eq!(explain("Traceback\nffi.error: boom\n", Kind::Audio), "ffi.error: boom");
    }

    #[test]
    fn cancel_interrupts_setup() {
        let handle = Handle::default();
        handle.cancel();
        let start = Instant::now();
        assert!(unless_cancelled(&handle, &|_| (), |_| std::thread::sleep(Duration::from_secs(5))).is_err());
        assert!(start.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn never_overwrites() {
        let dir = std::env::temp_dir().join(format!("dropdl-test-{}", std::process::id()));
        fs::create_dir_all(dir.join("in")).unwrap();
        for expected in ["a.mp4", "a (2).mp4"] {
            fs::write(dir.join("in/a.mp4"), "x").unwrap();
            assert_eq!(deliver(&dir.join("in/a.mp4"), &dir).unwrap(), dir.join(expected));
        }
        fs::remove_dir_all(&dir).unwrap();
    }
}
