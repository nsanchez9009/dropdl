//! The window. Plain AppKit: a link field, two big drop targets, a list.
use crate::{
    engine::{self, Event, Handle, Kind},
    tools,
};
use dispatch2::DispatchQueue;
use objc2::{
    DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send,
    rc::Retained,
    runtime::{AnyObject, NSObject, ProtocolObject, Sel},
    sel,
};
use objc2_app_kit::*;
use objc2_foundation::*;
use std::{
    cell::{OnceCell, RefCell},
    path::PathBuf,
    sync::{Arc, atomic::{AtomicUsize, Ordering::SeqCst}},
    thread,
    time::Duration,
};

const PAD: f64 = 14.0;
const TILE_TOP: f64 = 52.0;
const ROW_H: f64 = 60.0;
const FOOTER_H: f64 = 38.0;
const HINT: &str = "Drag a link here, or paste one with ⌘V.";

#[derive(PartialEq, Clone, Copy)]
enum State {
    Active,
    Done,
    Failed,
}

struct Row {
    id: isize,
    url: String,
    kind: Kind,
    state: State,
    files: Vec<PathBuf>,
    handle: Arc<Handle>,
    view: Retained<Flipped>,
    /// The real title once known, else the link.
    name: String,
    icon: Retained<NSImageView>,
    title: Retained<NSTextField>,
    status: Retained<NSTextField>,
    bar: Retained<NSProgressIndicator>,
    button: Retained<NSButton>,
}

struct Ui {
    root: Retained<Root>,
    window: Retained<NSWindow>,
    field: Retained<NSTextField>,
    audio: Retained<NSButton>,
    video: Retained<NSButton>,
    /// Accent frames shown over a tile while a link hovers it.
    audio_glow: Retained<NSBox>,
    video_glow: Retained<NSBox>,
    hint: Retained<NSTextField>,
    /// Counts messages, so an old one's timer can't clear a newer one.
    message: usize,
    clear: Retained<NSButton>,
    scroll: Retained<NSScrollView>,
    list: Retained<Flipped>,
    version: Retained<NSTextField>,
    github: Retained<NSButton>,
    update: Retained<NSButton>,
    line: Retained<NSBox>,
    /// A new version is in place and starts with the next launch.
    relaunch: bool,
    rows: Vec<Row>,
    next_id: isize,
    last_kind: Kind,
}

thread_local!(static UI: RefCell<Option<Ui>> = const { RefCell::new(None) });

fn with<R>(f: impl FnOnce(&mut Ui) -> R) -> Option<R> {
    UI.with(|ui| ui.try_borrow_mut().ok()?.as_mut().map(f))
}

define_class!(
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    struct Flipped;
    impl Flipped {
        #[unsafe(method(isFlipped))]
        fn is_flipped(&self) -> bool {
            true
        }
    }
);

define_class!(
    /// Fills the window, so a link can be dropped anywhere: left half is
    /// audio, right half is video.
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    struct Root;
    impl Root {
        #[unsafe(method(isFlipped))]
        fn is_flipped(&self) -> bool {
            true
        }
        #[unsafe(method(acceptsFirstResponder))]
        fn accepts_first_responder(&self) -> bool {
            true
        }
        #[unsafe(method(setFrameSize:))]
        fn set_frame_size(&self, size: NSSize) {
            let _: () = unsafe { msg_send![super(self), setFrameSize: size] };
            with(|ui| ui.layout());
        }
        // Cmd+V works without clicking the field first.
        #[unsafe(method(paste:))]
        fn paste(&self, _sender: Option<&AnyObject>) {
            let found = links_on(&NSPasteboard::generalPasteboard());
            with(|ui| {
                if found.is_empty() {
                    ui.say("The clipboard has no link.");
                } else {
                    ui.field.setStringValue(&NSString::from_str(&found.join(" ")));
                    ui.window.makeFirstResponder(Some(&ui.field));
                    ui.say("Click Audio or Video, or press Return.");
                }
            });
        }
        #[unsafe(method(draggingEntered:))]
        fn entered(&self, info: &ProtocolObject<dyn NSDraggingInfo>) -> NSDragOperation {
            self.hover(info)
        }
        #[unsafe(method(draggingUpdated:))]
        fn updated(&self, info: &ProtocolObject<dyn NSDraggingInfo>) -> NSDragOperation {
            self.hover(info)
        }
        #[unsafe(method(draggingExited:))]
        fn exited(&self, _info: Option<&ProtocolObject<dyn NSDraggingInfo>>) {
            with(|ui| ui.highlight(None));
        }
        #[unsafe(method(prepareForDragOperation:))]
        fn prepare(&self, _info: &ProtocolObject<dyn NSDraggingInfo>) -> bool {
            true
        }
        #[unsafe(method(performDragOperation:))]
        fn dropped(&self, info: &ProtocolObject<dyn NSDraggingInfo>) -> bool {
            let found = links_on(&info.draggingPasteboard());
            let kind = self.side(info);
            with(|ui| {
                ui.highlight(None);
                ui.add(&found, kind)
            })
            .unwrap_or(false)
        }
    }
);

impl Root {
    fn side(&self, info: &ProtocolObject<dyn NSDraggingInfo>) -> Kind {
        let x = self.convertPoint_fromView(info.draggingLocation(), None).x;
        if x < self.bounds().size.width / 2.0 { Kind::Audio } else { Kind::Video }
    }
    fn hover(&self, info: &ProtocolObject<dyn NSDraggingInfo>) -> NSDragOperation {
        with(|ui| ui.highlight(Some(self.side(info))));
        // Browsers differ in what they allow; accept whatever is on offer.
        let allowed = info.draggingSourceOperationMask();
        [NSDragOperation::Copy, NSDragOperation::Link, NSDragOperation::Generic]
            .into_iter()
            .find(|op| allowed.contains(*op))
            .unwrap_or(NSDragOperation::None)
    }
}

fn links_on(board: &NSPasteboard) -> Vec<String> {
    let mut found = Vec::new();
    for item in board.pasteboardItems().iter().flat_map(|items| items.iter()) {
        // The URL type is just the link; the text type can be the page title.
        let from = |t: &NSPasteboardType| item.stringForType(t).map(|s| engine::links(&s.to_string())).filter(|l| !l.is_empty());
        let links = unsafe { from(NSPasteboardTypeURL).or_else(|| from(NSPasteboardTypeString)) };
        found.extend(links.unwrap_or_default());
    }
    if found.is_empty() {
        if let Some(text) = unsafe { board.stringForType(NSPasteboardTypeString) } {
            found = engine::links(&text.to_string());
        }
    }
    found
}

#[derive(Default)]
struct Ivars {
    window: OnceCell<Retained<NSWindow>>,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = Ivars]
    struct Delegate;
    unsafe impl NSObjectProtocol for Delegate {}
    unsafe impl NSApplicationDelegate for Delegate {
        #[unsafe(method(applicationDidFinishLaunching:))]
        fn launched(&self, _n: &NSNotification) {
            let window = build(self);
            let _ = self.ivars().window.set(window);
            // Set up now, so the first download starts sooner, then keep the
            // tools current for as long as the window is open.
            thread::spawn(|| {
                loop {
                    let _ = tools::ensure(&|_| ());
                    if let Some(report) = tools::update_if_due() {
                        show_report(report);
                    }
                    thread::sleep(Duration::from_secs(3600));
                }
            });
        }
        #[unsafe(method(applicationShouldTerminateAfterLastWindowClosed:))]
        fn quit_on_close(&self, _app: &NSApplication) -> bool {
            true
        }
        #[unsafe(method(applicationWillTerminate:))]
        fn terminating(&self, _n: &NSNotification) {
            with(|ui| ui.rows.iter().for_each(|r| r.handle.cancel()));
        }
    }
    impl Delegate {
        #[unsafe(method(startAudio:))]
        fn start_audio(&self, _s: Option<&AnyObject>) {
            with(|ui| ui.add_from_field(Kind::Audio));
        }
        #[unsafe(method(startVideo:))]
        fn start_video(&self, _s: Option<&AnyObject>) {
            with(|ui| ui.add_from_field(Kind::Video));
        }
        /// Return in the link field repeats the last choice.
        #[unsafe(method(startLast:))]
        fn start_last(&self, _s: Option<&AnyObject>) {
            with(|ui| ui.add_from_field(ui.last_kind));
        }
        #[unsafe(method(rowButton:))]
        fn row_button(&self, sender: &NSButton) {
            with(|ui| ui.row_button(sender.tag()));
        }
        #[unsafe(method(checkForUpdates:))]
        fn check_for_updates(&self, _s: Option<&AnyObject>) {
            with(|ui| ui.update_clicked());
        }
        #[unsafe(method(openGitHub:))]
        fn open_github(&self, _s: Option<&AnyObject>) {
            if let Some(url) = NSURL::URLWithString(&NSString::from_str(tools::REPO)) {
                NSWorkspace::sharedWorkspace().openURL(&url);
            }
        }
        #[unsafe(method(clearFinished:))]
        fn clear_finished(&self, _s: Option<&AnyObject>) {
            with(|ui| {
                ui.rows.retain(|r| {
                    let keep = r.state == State::Active;
                    if !keep {
                        r.view.removeFromSuperview();
                    }
                    keep
                });
                ui.rest();
                ui.layout();
            });
        }
    }
);

fn rect(x: f64, y: f64, w: f64, h: f64) -> NSRect {
    NSRect::new(NSPoint::new(x, y), NSSize::new(w.max(0.0), h.max(0.0)))
}

fn button(text: &str, target: &AnyObject, action: Sel, mtm: MainThreadMarker) -> Retained<NSButton> {
    unsafe { NSButton::buttonWithTitle_target_action(&NSString::from_str(text), Some(target), Some(action), mtm) }
}

fn small_label(mtm: MainThreadMarker) -> Retained<NSTextField> {
    let label = NSTextField::wrappingLabelWithString(&NSString::new(), mtm);
    label.setFont(Some(&NSFont::systemFontOfSize(11.0)));
    label.setTextColor(Some(&NSColor::secondaryLabelColor()));
    label
}

impl Ui {
    /// Shows a short message for a few seconds, then the usual hint again.
    fn say(&mut self, text: &str) {
        self.message += 1;
        let current = self.message;
        self.hint.setStringValue(&NSString::from_str(text));
        self.hint.setTextColor(Some(&NSColor::labelColor()));
        announce(&self.window, text);
        thread::spawn(move || {
            thread::sleep(Duration::from_secs(5));
            DispatchQueue::main().exec_async(move || {
                with(|ui| if ui.message == current { ui.rest() });
            });
        });
    }

    /// The hint's resting state: instructions when empty, nothing otherwise.
    fn rest(&mut self) {
        self.message += 1;
        self.hint.setStringValue(&NSString::from_str(if self.rows.is_empty() { HINT } else { "" }));
        self.hint.setTextColor(Some(&NSColor::secondaryLabelColor()));
    }

    fn highlight(&self, kind: Option<Kind>) {
        self.audio_glow.setHidden(kind != Some(Kind::Audio));
        self.video_glow.setHidden(kind != Some(Kind::Video));
    }

    fn layout(&self) {
        let size = self.root.bounds().size;
        let empty = self.rows.is_empty();
        let small = !empty && size.height < 380.0;
        let (w, tile) = (size.width - PAD * 2.0, (size.width - PAD * 3.0) / 2.0);
        // With nothing to list, the drop targets fill the window.
        let tile_h = if empty { size.height - TILE_TOP - 36.0 - FOOTER_H } else if small { 56.0 } else { 104.0 };
        let list_top = TILE_TOP + tile_h + 36.0;
        self.field.setFrame(rect(PAD, PAD, w, 26.0));
        for (x, tile_view, glow) in [(PAD, &self.audio, &self.audio_glow), (PAD * 2.0 + tile, &self.video, &self.video_glow)] {
            tile_view.setImagePosition(if small { NSCellImagePosition::ImageLeading } else { NSCellImagePosition::ImageAbove });
            tile_view.setFrame(rect(x, TILE_TOP, tile, tile_h));
            glow.setFrame(rect(x, TILE_TOP, tile, tile_h));
        }
        self.hint.setAlignment(if empty { NSTextAlignment::Center } else { NSTextAlignment::Left });
        self.hint.setFrame(rect(PAD, list_top - 27.0, if empty { w } else { w - 66.0 }, 16.0));
        self.clear.setFrame(rect(PAD + w - 60.0, list_top - 31.0, 60.0, 22.0));
        self.clear.setHidden(self.rows.iter().all(|r| r.state == State::Active));

        let foot = size.height - FOOTER_H;
        self.update.setFrame(rect(PAD + w - 122.0, foot + 4.0, 122.0, 22.0));
        self.github.setFrame(rect(PAD + w - 180.0, foot + 4.0, 54.0, 22.0));
        self.version.setFrame(rect(PAD, foot + 8.0, w - 186.0, 16.0));

        let (list_h, rows_h) = (foot - list_top, ROW_H * self.rows.len() as f64);
        self.line.setHidden(rows_h <= list_h);
        self.line.setFrame(rect(0.0, foot, size.width, 1.0));
        self.scroll.setHidden(empty);
        self.scroll.setFrame(rect(0.0, list_top, size.width, list_h));
        self.list.setFrame(rect(0.0, 0.0, size.width, rows_h.max(list_h)));
        // Always-visible scroll bars take width away from the rows.
        self.scroll.tile();
        let row_w = self.scroll.contentSize().width;
        self.list.setFrame(rect(0.0, 0.0, row_w, rows_h.max(list_h)));
        for (i, row) in self.rows.iter().rev().enumerate() {
            let text_w = row_w - PAD * 2.0 - 32.0;
            let active = row.state == State::Active;
            row.view.setFrame(rect(0.0, i as f64 * ROW_H, row_w, ROW_H));
            row.icon.setFrame(rect(PAD, 8.0, 14.0, 14.0));
            row.title.setFrame(rect(PAD + 20.0, 6.0, text_w - 20.0, 18.0));
            row.button.setFrame(rect(row_w - PAD - 24.0, 18.0, 24.0, 24.0));
            row.bar.setHidden(!active);
            row.bar.setFrame(rect(PAD, 25.0, text_w, 12.0));
            row.status.setFrame(rect(PAD, if active { 39.0 } else { 25.0 }, text_w, if active { 16.0 } else { 31.0 }));
        }
    }

    fn update_clicked(&mut self) {
        if !self.relaunch {
            self.update.setEnabled(false);
            self.update.setTitle(&NSString::from_str("Check for Updates"));
            self.footer("Checking…", "");
            thread::spawn(|| show_report(tools::check_now()));
        } else if self.rows.iter().any(|r| r.state == State::Active) {
            self.footer("Finish downloads first", "");
        } else if let Some(app) = tools::app_bundle() {
            // A helper opens the new version once this one has quit.
            let wait = "while kill -0 $1 2>/dev/null; do sleep 0.1; done; open \"$2\"";
            let pid = std::process::id().to_string();
            let _ = std::process::Command::new("/bin/sh").args(["-c", wait, "sh", &pid]).arg(app).spawn();
            // Quit after this event, once the UI is no longer borrowed.
            DispatchQueue::main().exec_async(|| NSApplication::sharedApplication(MainThreadMarker::new().unwrap()).terminate(None));
        }
    }

    fn footer(&self, text: &str, tip: &str) {
        self.version.setStringValue(&NSString::from_str(text));
        self.version.setToolTip(Some(&NSString::from_str(if tip.is_empty() { text } else { tip })));
    }

    fn report(&mut self, report: tools::Report) {
        self.update.setEnabled(true);
        if let Some(version) = report.app {
            self.relaunch = true;
            self.update.setTitle(&NSString::from_str("Relaunch to Update"));
            // The one moment the footer should stand out.
            self.update.setBordered(true);
            self.update.setContentTintColor(None);
            self.update.setBezelColor(Some(&NSColor::controlAccentColor()));
            self.footer(&format!("{version} is ready"), "");
        } else if let Some(error) = report.error {
            self.update.setTitle(&NSString::from_str("Try Again"));
            self.footer("Update failed", &error);
        } else {
            let state = if report.tools { "tools updated" } else { "up to date" };
            self.footer(&format!("{} · {state}", tools::VERSION), "");
        }
    }

    fn add_from_field(&mut self, kind: Kind) {
        let text = self.field.stringValue().to_string();
        if text.trim().is_empty() {
            self.say("Paste a link first, or drop one here.");
            self.window.makeFirstResponder(Some(&self.field));
        } else if self.add(&engine::links(&text), kind) {
            self.field.setStringValue(&NSString::new());
            self.window.makeFirstResponder(Some(&self.root));
        }
    }

    fn add(&mut self, links: &[String], kind: Kind) -> bool {
        if links.is_empty() {
            self.say("That isn't a link.");
            return false;
        }
        self.last_kind = kind;
        for url in links {
            self.add_row(url.clone(), kind);
        }
        self.rest();
        self.layout();
        self.list.scrollPoint(NSPoint::new(0.0, 0.0));
        true
    }

    fn add_row(&mut self, url: String, kind: Kind) {
        let mtm = self.root.mtm();
        let id = self.next_id;
        self.next_id += 1;
        let view: Retained<Flipped> = unsafe { msg_send![Flipped::alloc(mtm), initWithFrame: rect(0.0, 0.0, 100.0, 60.0)] };
        let icon = NSImageView::new(mtm);
        let (symbol, spoken) = if kind == Kind::Audio { ("music.note", "Audio") } else { ("film", "Video") };
        icon.setImage(symbol_image(symbol, spoken).as_deref());
        icon.setContentTintColor(Some(&NSColor::secondaryLabelColor()));
        let title = NSTextField::labelWithString(&NSString::new(), mtm);
        let status = small_label(mtm);
        // Digits of equal width keep the progress line from jittering.
        status.setFont(Some(&NSFont::monospacedDigitSystemFontOfSize_weight(11.0, unsafe { NSFontWeightRegular })));
        status.setMaximumNumberOfLines(2);
        if let Some(cell) = status.cell() {
            cell.setTruncatesLastVisibleLine(true);
        }
        let bar = NSProgressIndicator::new(mtm);
        bar.setIndeterminate(false);
        bar.setControlSize(NSControlSize::Small);
        let target = NSApplication::sharedApplication(mtm).delegate().unwrap();
        let button = button("", target.as_ref(), sel!(rowButton:), mtm);
        button.setTag(id);
        button.setBordered(false);
        button.setImagePosition(NSCellImagePosition::ImageOnly);
        button.setContentTintColor(Some(&NSColor::secondaryLabelColor()));
        view.addSubview(&icon);
        view.addSubview(&title);
        view.addSubview(&bar);
        view.addSubview(&status);
        view.addSubview(&button);
        self.list.addSubview(&view);
        let name = url.trim_start_matches("https://").trim_start_matches("http://").trim_start_matches("www.").to_string();
        let mut row = Row { id, url, kind, state: State::Active, files: vec![], handle: Arc::default(), view, name, icon, title, status, bar, button };
        row.show_name(NSLineBreakMode::ByTruncatingMiddle);
        row.start();
        self.rows.push(row);
    }

    fn row_button(&mut self, id: isize) {
        let Some(row) = self.rows.iter_mut().find(|r| r.id == id) else { return };
        match row.state {
            State::Active => {
                row.status.setStringValue(&NSString::from_str("Cancelling…"));
                row.handle.cancel();
            }
            State::Done => {
                let urls: Vec<_> = row.files.iter().map(|f| NSURL::fileURLWithPath(&NSString::from_str(&f.to_string_lossy()))).collect();
                NSWorkspace::sharedWorkspace().activateFileViewerSelectingURLs(&NSArray::from_retained_slice(&urls));
            }
            State::Failed => {
                row.start();
                self.layout();
            }
        }
    }

    fn event(&mut self, id: isize, event: Event) {
        let Some(row) = self.rows.iter_mut().find(|r| r.id == id) else { return };
        let before = row.state;
        match event {
            Event::Status(s) => row.tell(&s),
            Event::Title(t) => {
                row.name = t;
                row.show_name(NSLineBreakMode::ByTruncatingTail);
            }
            Event::Progress(percent, s) => {
                row.bar.setDoubleValue(percent.unwrap_or(0.0));
                row.tell(&s);
            }
            Event::Done(files, detail) => {
                row.files = files;
                row.finish(State::Done, &detail);
            }
            Event::Failed(reason) => row.finish(State::Failed, &reason),
            Event::Cancelled => row.finish(State::Failed, "Cancelled"),
        }
        if row.state != before {
            self.layout();
        }
    }
}

fn show_report(report: tools::Report) {
    DispatchQueue::main().exec_async(move || {
        with(|ui| ui.report(report));
    });
}

fn symbol_image(name: &str, spoken: &str) -> Option<Retained<NSImage>> {
    NSImage::imageWithSystemSymbolName_accessibilityDescription(&NSString::from_str(name), Some(&NSString::from_str(spoken)))
}

/// Has VoiceOver read a message out.
fn announce(window: &NSWindow, text: &str) {
    let text = NSString::from_str(text);
    unsafe {
        let info = NSDictionary::from_slices::<NSString>(&[NSAccessibilityAnnouncementKey], &[text.as_ref() as &AnyObject]);
        NSAccessibilityPostNotificationWithUserInfo(window, NSAccessibilityAnnouncementRequestedNotification, Some(&info));
    }
}

impl Row {
    fn start(&mut self) {
        self.state = State::Active;
        self.handle = Arc::default();
        self.show_action();
        self.status.setFont(Some(&NSFont::monospacedDigitSystemFontOfSize_weight(11.0, unsafe { NSFontWeightRegular })));
        self.status.setTextColor(Some(&NSColor::secondaryLabelColor()));
        self.bar.setDoubleValue(0.0);
        let (id, url, kind, handle) = (self.id, self.url.clone(), self.kind, self.handle.clone());
        thread::spawn(move || {
            static RUN: AtomicUsize = AtomicUsize::new(0);
            let work = engine::scratch(RUN.fetch_add(1, SeqCst));
            let dest = tools::user_home().join("Downloads");
            engine::run(&url, kind, &work, &dest, &handle, &|event| {
                DispatchQueue::main().exec_async(move || {
                    with(|ui| ui.event(id, event));
                });
            });
        });
    }

    fn tell(&self, text: &str) {
        let text = NSString::from_str(text);
        self.status.setStringValue(&text);
        self.status.setToolTip(Some(&text));
    }

    fn show_name(&self, cut: NSLineBreakMode) {
        let name = NSString::from_str(&self.name);
        self.title.setStringValue(&name);
        self.title.setLineBreakMode(cut);
        self.title.setToolTip(Some(&name));
        self.show_action();
    }

    /// Makes the button match the state, for the eye and for VoiceOver.
    fn show_action(&self) {
        let (symbol, action) = match self.state {
            State::Active => ("xmark.circle.fill", "Cancel"),
            State::Done => ("magnifyingglass.circle.fill", "Show in Finder"),
            State::Failed => ("arrow.clockwise.circle.fill", "Retry"),
        };
        self.button.setImage(symbol_image(symbol, action).as_deref());
        self.button.setToolTip(Some(&NSString::from_str(action)));
        self.button.setAccessibilityLabel(Some(&NSString::from_str(&format!("{action}: {}", self.name))));
        self.bar.setAccessibilityLabel(Some(&NSString::from_str(&format!("Progress: {}", self.name))));
    }

    fn finish(&mut self, state: State, text: &str) {
        self.state = state;
        self.show_action();
        if state == State::Failed && text != "Cancelled" {
            self.status.setFont(Some(&NSFont::systemFontOfSize_weight(11.0, unsafe { NSFontWeightMedium })));
            self.status.setTextColor(Some(&NSColor::systemRedColor()));
            if let Some(window) = self.view.window() {
                announce(&window, &format!("{} failed: {text}", self.name));
            }
        }
        self.tell(text);
    }
}

fn glow(mtm: MainThreadMarker) -> Retained<NSBox> {
    let glow = NSBox::new(mtm);
    let accent = NSColor::controlAccentColor();
    glow.setBoxType(NSBoxType::Custom);
    glow.setTitlePosition(NSTitlePosition::NoTitle);
    glow.setCornerRadius(8.0);
    glow.setBorderWidth(2.0);
    glow.setBorderColor(&accent);
    glow.setFillColor(&accent.colorWithAlphaComponent(0.14));
    glow.setHidden(true);
    glow
}

fn tile(text: &str, symbol: &str, key: &str, target: &AnyObject, action: Sel, mtm: MainThreadMarker) -> Retained<NSButton> {
    let b = button(text, target, action, mtm);
    b.setBezelStyle(NSBezelStyle::FlexiblePush);
    b.setFont(Some(&NSFont::systemFontOfSize(15.0)));
    b.setImage(symbol_image(symbol, text).as_deref());
    b.setSymbolConfiguration(Some(&NSImageSymbolConfiguration::configurationWithPointSize_weight(24.0, unsafe { NSFontWeightRegular })));
    b.setKeyEquivalent(&NSString::from_str(key));
    b.setKeyEquivalentModifierMask(NSEventModifierFlags::Command);
    b.setToolTip(Some(&NSString::from_str(&format!("⌘{key}"))));
    b.setImageHugsTitle(true);
    b
}

fn build(delegate: &Delegate) -> Retained<NSWindow> {
    let mtm = delegate.mtm();
    let frame = rect(0.0, 0.0, 420.0, 460.0);
    let style = NSWindowStyleMask::Titled | NSWindowStyleMask::Closable | NSWindowStyleMask::Miniaturizable | NSWindowStyleMask::Resizable;
    let window = unsafe { NSWindow::initWithContentRect_styleMask_backing_defer(NSWindow::alloc(mtm), frame, style, NSBackingStoreType::Buffered, false) };
    unsafe { window.setReleasedWhenClosed(false) };
    window.setTitle(&NSString::from_str("dropdl"));
    window.setContentMinSize(NSSize::new(340.0, 300.0));

    let root: Retained<Root> = unsafe { msg_send![Root::alloc(mtm), initWithFrame: frame] };
    let types = unsafe { [NSPasteboardTypeURL, NSPasteboardTypeString] };
    root.registerForDraggedTypes(&NSArray::from_slice(&types));
    let field = NSTextField::textFieldWithString(&NSString::new(), mtm);
    field.setPlaceholderString(Some(&NSString::from_str("Paste a link")));
    let target: &AnyObject = delegate.as_ref();
    unsafe {
        field.setTarget(Some(target));
        field.setAction(Some(sel!(startLast:)));
    }
    // Only Return should start a download, not clicking somewhere else.
    if let Some(cell) = field.cell() {
        cell.setSendsActionOnEndEditing(false);
    }
    let audio = tile("Audio", "music.note", "1", target, sel!(startAudio:), mtm);
    let video = tile("Video", "film", "2", target, sel!(startVideo:), mtm);
    let hint = small_label(mtm);
    let clear = button("Clear", target, sel!(clearFinished:), mtm);
    let version = small_label(mtm);
    let github = button("GitHub", target, sel!(openGitHub:), mtm);
    let update = button("Check for Updates", target, sel!(checkForUpdates:), mtm);
    for small in [&clear, &github, &update] {
        small.setControlSize(NSControlSize::Small);
        small.setFont(Some(&NSFont::systemFontOfSize(11.0)));
    }
    for quiet in [&github, &update] {
        quiet.setBordered(false);
        quiet.setContentTintColor(Some(&NSColor::secondaryLabelColor()));
    }
    let (audio_glow, video_glow) = (glow(mtm), glow(mtm));
    let line = NSBox::new(mtm);
    line.setBoxType(NSBoxType::Separator);
    let list: Retained<Flipped> = unsafe { msg_send![Flipped::alloc(mtm), initWithFrame: frame] };
    let scroll = NSScrollView::new(mtm);
    scroll.setHasVerticalScroller(true);
    scroll.setAutohidesScrollers(true);
    scroll.setDrawsBackground(false);
    scroll.setDocumentView(Some(&list));
    root.addSubview(&field);
    root.addSubview(&audio);
    root.addSubview(&video);
    root.addSubview(&audio_glow);
    root.addSubview(&video_glow);
    root.addSubview(&hint);
    root.addSubview(&clear);
    root.addSubview(&scroll);
    root.addSubview(&version);
    root.addSubview(&github);
    root.addSubview(&update);
    root.addSubview(&line);

    window.setContentView(Some(&root));
    let mut ui = Ui { root, window: window.clone(), field, audio, video, audio_glow, video_glow, hint, message: 0, clear, scroll, list, version, github, update, line, relaunch: false, rows: vec![], next_id: 1, last_kind: Kind::Audio };
    ui.rest();
    ui.footer(&format!("Version {}", tools::VERSION), "");
    ui.layout();
    window.setAutorecalculatesKeyViewLoop(true);
    window.center();
    window.setFrameAutosaveName(&NSString::from_str("main"));
    window.makeKeyAndOrderFront(None);
    window.makeFirstResponder(Some(&ui.root));
    UI.with(|slot| *slot.borrow_mut() = Some(ui));
    // Restoring the saved window size happened before the UI could follow it.
    with(|ui| ui.layout());
    window
}

/// Cut, copy, paste and quit shortcuts only work if a menu defines them.
fn menu(app: &NSApplication, mtm: MainThreadMarker) {
    let bar = NSMenu::new(mtm);
    let menus: [(&str, &[(&str, Sel, &str)]); 2] = [
        ("dropdl", &[("Check for Updates", sel!(checkForUpdates:), ""), ("dropdl on GitHub", sel!(openGitHub:), ""), ("Hide dropdl", sel!(hide:), "h"), ("Minimize", sel!(performMiniaturize:), "m"), ("Close Window", sel!(performClose:), "w"), ("Quit dropdl", sel!(terminate:), "q")]),
        ("Edit", &[("Undo", sel!(undo:), "z"), ("Cut", sel!(cut:), "x"), ("Copy", sel!(copy:), "c"), ("Paste", sel!(paste:), "v"), ("Select All", sel!(selectAll:), "a")]),
    ];
    for (name, items) in menus {
        let menu = NSMenu::initWithTitle(NSMenu::alloc(mtm), &NSString::from_str(name));
        for (title, action, key) in items {
            unsafe { menu.addItemWithTitle_action_keyEquivalent(&NSString::from_str(title), Some(*action), &NSString::from_str(key)) };
        }
        let holder = NSMenuItem::new(mtm);
        holder.setSubmenu(Some(&menu));
        bar.addItem(&holder);
    }
    app.setMainMenu(Some(&bar));
}

pub fn run() {
    let mtm = MainThreadMarker::new().expect("main thread");
    engine::clean_leftovers();
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Regular);
    menu(&app, mtm);
    let delegate: Retained<Delegate> = {
        let this = Delegate::alloc(mtm).set_ivars(Ivars::default());
        unsafe { msg_send![super(this), init] }
    };
    app.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
    app.run();
}
