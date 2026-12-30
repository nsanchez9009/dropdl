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
const TILE_H: f64 = 104.0;
const LIST_TOP: f64 = 192.0;
const HINT: &str = "Drop a link on Audio or Video, or paste one and click.";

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
    hint: Retained<NSTextField>,
    clear: Retained<NSButton>,
    scroll: Retained<NSScrollView>,
    list: Retained<Flipped>,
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
                    ui.say("Now click Audio or Video.");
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
                    tools::update_if_due();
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
    fn say(&self, text: &str) {
        self.hint.setStringValue(&NSString::from_str(text));
    }

    fn highlight(&self, kind: Option<Kind>) {
        self.audio.highlight(kind == Some(Kind::Audio));
        self.video.highlight(kind == Some(Kind::Video));
    }

    fn layout(&self) {
        let size = self.root.bounds().size;
        let (w, tile) = (size.width - PAD * 2.0, (size.width - PAD * 3.0) / 2.0);
        self.field.setFrame(rect(PAD, PAD, w, 26.0));
        self.audio.setFrame(rect(PAD, TILE_TOP, tile, TILE_H));
        self.video.setFrame(rect(PAD * 2.0 + tile, TILE_TOP, tile, TILE_H));
        self.hint.setFrame(rect(PAD, LIST_TOP - 27.0, w - 66.0, 16.0));
        self.clear.setFrame(rect(PAD + w - 60.0, LIST_TOP - 31.0, 60.0, 22.0));
        self.clear.setHidden(self.rows.iter().all(|r| r.state == State::Active));
        self.scroll.setFrame(rect(0.0, LIST_TOP, size.width, size.height - LIST_TOP));
        let mut y = 0.0;
        for row in self.rows.iter().rev() {
            // Failed rows get room for the whole reason.
            let h = if row.state == State::Failed { 82.0 } else { 60.0 };
            row.view.setFrame(rect(0.0, y, size.width, h));
            row.title.setFrame(rect(PAD, 6.0, w - 82.0, 18.0));
            row.button.setFrame(rect(PAD + w - 74.0, 12.0, 74.0, 26.0));
            row.bar.setHidden(row.state != State::Active);
            row.bar.setFrame(rect(PAD, 25.0, w - 82.0, 12.0));
            let top = if row.state == State::Active { 39.0 } else { 25.0 };
            row.status.setFrame(rect(PAD, top, w - 82.0, h - top - 4.0));
            y += h;
        }
        self.list.setFrame(rect(0.0, 0.0, size.width, y.max(size.height - LIST_TOP)));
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
        self.say(HINT);
        self.layout();
        true
    }

    fn add_row(&mut self, url: String, kind: Kind) {
        let mtm = self.root.mtm();
        let id = self.next_id;
        self.next_id += 1;
        let view: Retained<Flipped> = unsafe { msg_send![Flipped::alloc(mtm), initWithFrame: rect(0.0, 0.0, 100.0, 60.0)] };
        let title = NSTextField::labelWithString(&NSString::from_str(&label(kind, &url)), mtm);
        title.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);
        let status = small_label(mtm);
        let bar = NSProgressIndicator::new(mtm);
        bar.setIndeterminate(false);
        bar.setControlSize(NSControlSize::Small);
        let target = NSApplication::sharedApplication(mtm).delegate().unwrap();
        let button = button("Cancel", target.as_ref(), sel!(rowButton:), mtm);
        button.setTag(id);
        view.addSubview(&title);
        view.addSubview(&bar);
        view.addSubview(&status);
        view.addSubview(&button);
        self.list.addSubview(&view);
        self.rows.push(Row { id, url, kind, state: State::Active, files: vec![], handle: Arc::default(), view, title, status, bar, button });
        self.rows.last_mut().unwrap().start();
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
            Event::Title(t) => row.title.setStringValue(&NSString::from_str(&label(row.kind, &t))),
            Event::Progress(percent, s) => {
                row.bar.setDoubleValue(percent.unwrap_or(0.0));
                row.tell(&s);
            }
            Event::Done(files, detail) => {
                row.files = files;
                row.finish(State::Done, "Show", &detail);
            }
            Event::Failed(reason) => row.finish(State::Failed, "Retry", &reason),
            Event::Cancelled => row.finish(State::Failed, "Retry", "Cancelled"),
        }
        if row.state != before {
            self.layout();
        }
    }
}

fn label(kind: Kind, text: &str) -> String {
    format!("{} {text}", if kind == Kind::Audio { "♪" } else { "▶" })
}

impl Row {
    fn start(&mut self) {
        self.state = State::Active;
        self.handle = Arc::default();
        self.button.setTitle(&NSString::from_str("Cancel"));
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

    fn finish(&mut self, state: State, button: &str, text: &str) {
        self.state = state;
        self.button.setTitle(&NSString::from_str(button));
        if state == State::Failed && text != "Cancelled" {
            self.status.setTextColor(Some(&NSColor::systemRedColor()));
        }
        self.tell(text);
    }
}

fn tile(text: &str, symbol: &str, target: &AnyObject, action: Sel, mtm: MainThreadMarker) -> Retained<NSButton> {
    let b = button(text, target, action, mtm);
    b.setBezelStyle(NSBezelStyle::FlexiblePush);
    b.setFont(Some(&NSFont::systemFontOfSize(15.0)));
    b.setImage(NSImage::imageWithSystemSymbolName_accessibilityDescription(&NSString::from_str(symbol), None).as_deref());
    b.setImagePosition(NSCellImagePosition::ImageAbove);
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
    let audio = tile("Audio", "music.note", target, sel!(startAudio:), mtm);
    let video = tile("Video", "film", target, sel!(startVideo:), mtm);
    let hint = small_label(mtm);
    let clear = button("Clear", target, sel!(clearFinished:), mtm);
    clear.setControlSize(NSControlSize::Small);
    clear.setFont(Some(&NSFont::systemFontOfSize(11.0)));
    let list: Retained<Flipped> = unsafe { msg_send![Flipped::alloc(mtm), initWithFrame: frame] };
    let scroll = NSScrollView::new(mtm);
    scroll.setHasVerticalScroller(true);
    scroll.setAutohidesScrollers(true);
    scroll.setDrawsBackground(false);
    scroll.setDocumentView(Some(&list));
    root.addSubview(&field);
    root.addSubview(&audio);
    root.addSubview(&video);
    root.addSubview(&hint);
    root.addSubview(&clear);
    root.addSubview(&scroll);

    window.setContentView(Some(&root));
    let ui = Ui { root, window: window.clone(), field, audio, video, hint, clear, scroll, list, rows: vec![], next_id: 1, last_kind: Kind::Audio };
    ui.say(HINT);
    ui.layout();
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
        ("dropdl", &[("Hide dropdl", sel!(hide:), "h"), ("Close Window", sel!(performClose:), "w"), ("Quit dropdl", sel!(terminate:), "q")]),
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
