mod engine;
mod tools;
mod ui;

use engine::{Event, Handle, Kind};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let kind = match args.first().map(String::as_str) {
        Some("audio") => Kind::Audio,
        Some("video") => Kind::Video,
        Some("-h" | "--help") => {
            println!("dropdl                            open the window\ndropdl audio|video <link> [dir]   download without a window");
            return;
        }
        Some("--version") => return println!("{}", tools::VERSION),
        _ => return ui::run(),
    };
    let Some(url) = args.get(1).and_then(|a| engine::links(a).into_iter().next()) else {
        eprintln!("No link given");
        std::process::exit(2);
    };
    let dest = args.get(2).map_or_else(|| tools::user_home().join("Downloads"), Into::into);
    let work = engine::scratch(0);
    tools::update_if_due();
    let failed = std::cell::Cell::new(false);
    engine::run(&url, kind, &work, &dest, &Handle::default(), &|event| match event {
        Event::Status(s) => println!("{s}"),
        Event::Title(t) => println!("Title: {t}"),
        Event::Progress(_, s) => println!("  {s}"),
        Event::Done(files, detail) => {
            println!("Done: {detail}");
            files.iter().for_each(|f| println!("{}", f.display()));
        }
        Event::Failed(reason) => {
            eprintln!("Failed: {reason}");
            failed.set(true);
        }
        Event::Cancelled => failed.set(true),
    });
    std::process::exit(failed.get() as i32);
}
