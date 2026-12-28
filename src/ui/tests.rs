//! Drives the whole window without a screen: events go in, files and state come out.

use super::*;
use std::fs;
use std::path::Path;
use std::sync::{Mutex, MutexGuard, Once};
use std::time::{SystemTime, UNIX_EPOCH};

/// Jobs run one after another, so parallel tests would only wait for each other.
static ONE: Mutex<()> = Mutex::new(());

struct Window {
    ctx: Context,
    app: App,
    root: PathBuf,
    copied: String,
    width: f32,
    _turn: MutexGuard<'static, ()>,
}

#[derive(Debug)]
struct File(PathBuf);

impl DroppedFile for File {
    fn path(&self) -> &Path {
        &self.0
    }
    fn bytes(&self) -> Result<Vec<u8>, String> {
        Err("not needed".into())
    }
}

fn key(key: Key, modifiers: Modifiers) -> Event {
    Event::Key { key, physical_key: None, pressed: true, repeat: false, modifiers }
}

fn plain(k: Key) -> Event {
    key(k, Modifiers::NONE)
}

impl Window {
    /// A window that shows a new folder with these files. The folder stays in the temporary folder.
    fn new(name: &str, files: &[&str]) -> Self {
        let turn = ONE.lock().unwrap_or_else(|e| e.into_inner());
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("zipline-window-{name}-{now}"));
        fs::create_dir_all(&root).unwrap();
        static SETUP: Once = Once::new();
        // SAFETY: all tests that could read variables wait for `ONE`.
        SETUP.call_once(|| unsafe { std::env::set_var("ZIPLINE_CONFIG", root.with_extension("config")) });
        for f in files {
            let p = root.join(f);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(&p, f).unwrap();
        }
        let ctx = Context::default();
        theme::apply(&ctx);
        let settings = Settings { folders: [root.to_string_lossy().into_owned(), String::new()], ..Default::default() };
        let mut w = Self { app: App::with_settings(ctx.clone(), settings), ctx, root, copied: String::new(), width: 1000.0, _turn: turn };
        w.settle();
        w
    }

    fn input(&mut self, input: RawInput) {
        let input = RawInput { screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(self.width, 700.0))), ..input };
        let mut out = self.ctx.run_ui(input, |ui| self.app.show(ui));
        // There is no screen that would need them.
        out.textures_delta.clear();
        for c in out.platform_output.commands {
            if let OutputCommand::CopyText(t) = c {
                self.copied = t;
            }
        }
    }

    /// Click on the entry with this name in one of the columns that lead to the open folder or away from it.
    fn click_side(&mut self, name: &str) {
        self.ctx.enable_accesskit();
        let mut at = None;
        for _ in 0..3 {
            let input = RawInput { screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(self.width, 700.0))), ..Default::default() };
            let out = self.ctx.run_ui(input, |ui| self.app.show(ui));
            let nodes = out.platform_output.accesskit_update.map(|u| u.nodes).unwrap_or_default();
            at = nodes.iter().filter(|(_, n)| n.role() == accesskit::Role::ListBoxOption && n.label() == Some(name)).find_map(|(_, n)| n.bounds()).or(at);
        }
        let b = at.expect("the entry is not in a column");
        let pos = pos2((b.x0 + 30.0) as f32, ((b.y0 + b.y1) / 2.0) as f32);
        let button = |pressed| Event::PointerButton { pos, button: PointerButton::Primary, pressed, modifiers: Modifiers::NONE };
        self.input(RawInput { events: vec![Event::PointerMoved(pos)], ..Default::default() });
        self.input(RawInput { events: vec![button(true)], ..Default::default() });
        self.send(vec![button(false)]);
    }

    /// What the preview shows, once it is there.
    fn previewed(&mut self) -> String {
        let end = Instant::now() + Duration::from_secs(10);
        loop {
            self.input(RawInput::default());
            let t = self.app.preview.as_ref().map(|p| p.describe()).unwrap_or_default();
            if !t.is_empty() {
                return t;
            }
            assert!(Instant::now() < end, "no preview");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn send(&mut self, events: Vec<Event>) {
        self.input(RawInput { events, ..Default::default() });
        self.settle();
    }

    /// Wait until folders have loaded, transfers are done and the search has ended.
    fn settle(&mut self) {
        let end = Instant::now() + Duration::from_secs(30);
        loop {
            self.input(RawInput::default());
            let a = &self.app;
            let searching = a.typed_at.is_some() || a.results.as_ref().is_some_and(|r| !r.search.is_done());
            if a.loading.is_none() && !searching && a.cards.iter().all(|c| c.settled) {
                break;
            }
            assert!(Instant::now() < end, "the window does not come to rest");
            std::thread::sleep(Duration::from_millis(5));
        }
        self.input(RawInput::default());
    }

    fn open(&mut self, dir: &str) {
        self.app.act(Action::Local(self.path(dir)));
        self.settle();
    }

    fn path(&self, p: &str) -> String {
        if p.is_empty() { self.root.to_string_lossy().into_owned() } else { p.split('/').fold(self.root.clone(), |a, n| a.join(n)).to_string_lossy().into_owned() }
    }

    fn select(&mut self, names: &[&str]) {
        let paths: Vec<String> = names.iter().map(|n| self.path(n)).collect();
        self.app.list().select_paths(&paths, true);
        assert_eq!(self.app.list().chosen().len(), names.len());
    }

    fn selected(&mut self) -> Vec<String> {
        self.app.list().chosen().into_iter().map(|e| e.name).collect()
    }

    fn search(&mut self, text: &str) {
        self.send(vec![key(Key::F, Modifiers::COMMAND)]);
        self.send(vec![Event::Text(text.into())]);
        assert!(self.app.results.is_some());
    }

    fn names(&self, dir: &str) -> Vec<String> {
        let mut v: Vec<_> = fs::read_dir(self.path(dir)).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        v.sort();
        v
    }

    fn read(&self, p: &str) -> String {
        fs::read_to_string(self.path(p)).unwrap()
    }

    fn notice(&self) -> &str {
        self.app.notice.as_ref().map(|n| n.0.as_str()).unwrap_or_default()
    }
}

#[test]
fn copy_and_paste_with_the_keyboard() {
    let mut w = Window::new("copy", &["a.txt", "b.txt", "sub/c.txt", "to/keep.txt"]);
    w.select(&["a.txt", "sub"]);
    w.send(vec![Event::Copy]);
    assert!(w.copied.contains("a.txt") && w.copied.contains("sub"), "needed for Ctrl+V to arrive");
    w.open("to");
    w.send(vec![Event::Paste(String::new())]);
    assert_eq!(w.names("to"), ["a.txt", "keep.txt", "sub"]);
    assert_eq!(w.read("to/sub/c.txt"), "sub/c.txt");
    assert_eq!(w.names(""), ["a.txt", "b.txt", "sub", "to"]);
    assert_eq!(w.app.files.len(), 3, "the open folder shows what has arrived");
    assert!(w.app.clipboard.is_some(), "copied items can be pasted again");
}

#[test]
fn cut_and_paste_moves_once() {
    let mut w = Window::new("cut", &["a.txt", "sub/c.txt", "to/keep.txt"]);
    w.select(&["a.txt", "sub"]);
    w.send(vec![Event::Cut]);
    w.open("to");
    w.send(vec![Event::Paste(String::new())]);
    assert_eq!(w.names("to"), ["a.txt", "keep.txt", "sub"]);
    assert_eq!(w.names(""), ["to"]);
    assert!(w.app.clipboard.is_none());
    assert!(!w.app.settings.options.move_files && !Settings::load().options.move_files, "moving is not remembered");
    w.send(vec![Event::Paste(String::new())]);
    assert!(w.notice().starts_with("Nothing to paste"));
}

#[test]
fn pasting_into_the_same_folder_makes_copies() {
    let mut w = Window::new("same", &["a.txt", "a (2).txt", "my.dir/c.txt"]);
    w.select(&["a.txt", "my.dir"]);
    w.send(vec![Event::Copy, Event::Paste(String::new())]);
    assert_eq!(w.names(""), ["a (2).txt", "a (3).txt", "a.txt", "my.dir", "my.dir (2)"]);
    assert_eq!((w.read("a (2).txt").as_str(), w.read("a (3).txt").as_str()), ("a (2).txt", "a.txt"));
    assert_eq!(w.names("my.dir"), ["c.txt"]);
    assert_eq!(w.read("my.dir (2)/c.txt"), "my.dir/c.txt");

    w.send(vec![Event::Cut, Event::Paste(String::new())]);
    assert!(w.notice().contains("already in this folder"));
    assert_eq!(w.names("").len(), 5);
    assert!(w.app.clipboard.is_some());

    w.select(&["my.dir"]);
    w.send(vec![Event::Copy]);
    w.open("my.dir");
    w.send(vec![Event::Paste(String::new())]);
    assert!(w.notice().contains("cannot be copied into itself"));
}

#[test]
fn moving_around() {
    let mut w = Window::new("nav", &["one/two/x.txt", "one/y.txt", "z.txt"]);
    let alt = |k| key(k, Modifiers::ALT);
    w.send(vec![plain(Key::ArrowDown)]);
    assert_eq!(w.selected(), ["one"]);
    w.send(vec![plain(Key::Enter)]);
    assert_eq!(w.app.dir, w.path("one"));
    w.send(vec![Event::Text("tw".into())]);
    assert_eq!(w.selected(), ["two"]);
    w.send(vec![plain(Key::Enter)]);
    assert_eq!(w.app.dir, w.path("one/two"));
    w.send(vec![plain(Key::Backspace)]);
    assert_eq!((w.app.dir.clone(), w.selected()), (w.path("one"), vec!["two".to_string()]));
    w.send(vec![alt(Key::ArrowLeft)]);
    assert_eq!(w.app.dir, w.path("one/two"));
    let button = |button| Event::PointerButton { pos: pos2(500.0, 300.0), button, pressed: true, modifiers: Modifiers::NONE };
    w.send(vec![button(PointerButton::Extra1)]);
    w.send(vec![button(PointerButton::Extra1)]);
    assert_eq!(w.app.dir, w.path(""));
    w.send(vec![button(PointerButton::Extra1)]);
    assert_eq!(w.app.dir, w.path(""), "there is nothing before the first folder");
    w.send(vec![button(PointerButton::Extra2)]);
    assert_eq!(w.app.dir, w.path("one"));
    w.send(vec![alt(Key::ArrowUp)]);
    assert_eq!((w.app.dir.clone(), w.app.position), (w.path(""), 2), "a new way replaces the old one");
    assert_eq!(w.app.history.len(), 3);

    w.send(vec![key(Key::A, Modifiers::COMMAND)]);
    assert_eq!(w.selected(), ["one", "z.txt"]);
    w.send(vec![plain(Key::Home), key(Key::End, Modifiers::SHIFT)]);
    assert_eq!(w.selected().len(), 2);
    w.send(vec![plain(Key::Escape)]);
    assert!(w.selected().is_empty());

    let crumbs = w.app.crumbs();
    assert_eq!(crumbs[0], ("This PC".into(), String::new()));
    assert_eq!(crumbs.last().unwrap().1, w.path(""));
}

#[test]
fn moving_around_with_the_mouse() {
    let mut w = Window::new("mouse", &["one/x.txt", "two/y.txt"]);
    let at = |y| pos2(500.0, y);
    let press = |y, button, pressed| Event::PointerButton { pos: at(y), button, pressed, modifiers: Modifiers::NONE };
    // Down the list until the first row has been hit.
    let y = (80..400).step_by(8).map(|y| y as f32).find(|&y| {
        w.send(vec![Event::PointerMoved(at(y))]);
        w.send(vec![press(y, PointerButton::Primary, true)]);
        w.send(vec![press(y, PointerButton::Primary, false)]);
        w.selected() == ["one"]
    });
    let y = y.expect("a click selects") + 32.0;
    w.send(vec![Event::PointerMoved(at(y))]);
    w.send(vec![press(y, PointerButton::Secondary, true)]);
    w.send(vec![press(y, PointerButton::Secondary, false)]);
    assert_eq!(w.selected(), ["two"], "the menu is about the item under it");
    assert!(w.ctx.any_popup_open());
    w.send(vec![plain(Key::Escape)]);
    assert!(!w.ctx.any_popup_open());
    // Long enough that the next click does not count together with the last one.
    (0..60).for_each(|_| w.input(RawInput::default()));
    for _ in 0..2 {
        w.input(RawInput { events: vec![press(y, PointerButton::Primary, true)], ..Default::default() });
        w.input(RawInput { events: vec![press(y, PointerButton::Primary, false)], ..Default::default() });
    }
    w.settle();
    assert_eq!(w.app.dir, w.path("two"));
}

#[test]
fn typing_an_address() {
    let mut w = Window::new("address", &["one/x.txt"]);
    w.send(vec![key(Key::L, Modifiers::COMMAND)]);
    let to = w.path("one");
    // Everything is selected, so typing replaces it.
    w.send(vec![Event::Text(to.clone())]);
    w.send(vec![plain(Key::Enter)]);
    assert_eq!(w.app.dir, to);
    w.app.act(Action::Go(w.path("missing")));
    w.settle();
    assert!(w.app.error.is_some());
    assert_eq!((w.app.dir.clone(), w.app.history.len()), (to, 2), "the open folder stays");
}

#[test]
fn searching_and_copying_results() {
    let mut w = Window::new("search", &["a/photo.jpg", "b/photo.jpg", "b/deep/photo.jpg", "b/note.txt", "to/x.txt"]);
    w.search("photo");
    assert_eq!(w.app.list().len(), 3);
    // Letters and Ctrl+V still belong to the search box.
    w.send(vec![Event::Paste("nothing".into())]);
    assert!(w.notice().is_empty() && w.app.cards.is_empty());
    w.app.query = "photo".into();
    w.app.start_search();
    w.settle();
    w.app.act(Action::SelectAll);
    w.app.act(Action::Copy);
    w.app.act(Action::Paste);
    assert!(w.notice().contains("search results"));
    w.open("to");
    assert!(w.app.results.is_none() && w.app.query.is_empty());
    w.app.act(Action::Paste);
    w.settle();
    assert_eq!(w.names("to"), ["photo (2).jpg", "photo (3).jpg", "photo.jpg", "x.txt"]);
    let mut all: Vec<_> = ["to/photo.jpg", "to/photo (2).jpg", "to/photo (3).jpg"].map(|p| w.read(p)).into();
    all.sort();
    assert_eq!(all, ["a/photo.jpg", "b/deep/photo.jpg", "b/photo.jpg"]);

    w.open("");
    w.search("*.txt");
    assert_eq!(w.app.list().len(), 2);
    w.app.act(Action::Location(w.path("b/note.txt")));
    w.settle();
    assert_eq!((w.app.dir.clone(), w.selected()), (w.path("b"), vec!["note.txt".to_string()]));
    w.search("deep");
    w.send(vec![plain(Key::Escape)]);
    assert!(w.app.results.is_none());
}

#[test]
fn moving_results_that_contain_each_other() {
    let mut w = Window::new("nested", &["src/box/box.txt", "src/box/other.txt", "to/x.txt"]);
    w.open("src");
    w.search("box");
    w.app.act(Action::SelectAll);
    assert_eq!(w.selected().len(), 2);
    w.app.act(Action::Cut);
    w.open("to");
    w.app.act(Action::Paste);
    w.settle();
    assert_eq!(w.app.cards[0].job.failure_count(), 0);
    assert_eq!((w.names("to"), w.names("to/box"), w.names("src").len()), (vec!["box".to_string(), "x.txt".into()], vec!["box.txt".to_string(), "other.txt".into()], 0));
}

#[test]
fn dropped_files_are_only_copied_after_a_question() {
    let mut w = Window::new("drop", &["a.txt", "dir/b.txt", "to/x.txt"]);
    w.open("to");
    let files = ["a.txt", "dir"].map(|p| Arc::new(File(w.path(p).into())) as DroppedFileHandle);
    w.input(RawInput { dropped_files: files.to_vec(), ..Default::default() });
    assert!(matches!(w.app.dialog, Some(Dialog::Drop(_))) && w.app.cards.is_empty());
    // Keys belong to the question now.
    w.send(vec![Event::Paste(String::new()), plain(Key::Backspace)]);
    assert_eq!((w.app.dir.clone(), w.names("to").len()), (w.path("to"), 1));
    w.app.answer(Answer::CopyDropped);
    w.settle();
    assert_eq!(w.names("to"), ["a.txt", "dir", "x.txt"]);

    w.app.act(Action::Local(String::new()));
    w.settle();
    w.input(RawInput { dropped_files: files.to_vec(), ..Default::default() });
    assert!(w.app.dialog.is_none() && w.notice().contains("Open a drive"));
}

#[test]
fn ctrl_v_works_without_text_on_the_clipboard() {
    let mut w = Window::new("release", &["a.txt", "to/x.txt"]);
    w.select(&["a.txt"]);
    w.app.act(Action::Copy);
    w.open("to");
    let released = || Event::Key { key: Key::V, physical_key: None, pressed: false, repeat: false, modifiers: Modifiers::COMMAND };
    w.send(vec![released()]);
    assert_eq!((w.names("to").len(), w.app.cards.len()), (2, 1));
    w.send(vec![Event::Paste("x".into())]);
    w.send(vec![released()]);
    assert_eq!(w.app.cards.len(), 2, "pressing and letting go is one paste");
}

#[test]
fn a_refresh_keeps_selection_and_hidden_files_are_never_chosen_by_surprise() {
    let mut w = Window::new("refresh", &["a.txt", "b.txt", "c.txt"]);
    w.select(&["b.txt"]);
    fs::write(w.path("aa.txt"), "new").unwrap();
    w.send(vec![plain(Key::F5)]);
    assert_eq!((w.app.files.len(), w.selected()), (4, vec!["b.txt".to_string()]));
    let entry = |name: &str, hidden| Entry { name: name.into(), path: name.into(), hidden, ..Default::default() };
    let mut l = FileList::new(vec![entry("seen", false), entry("secret", true)], (Sort::Name, true), true, false);
    l.select_all();
    assert_eq!(l.chosen().len(), 2);
    l.show_hidden = false;
    l.arrange();
    assert_eq!((l.len(), l.chosen().len()), (1, 1));
}

#[test]
fn a_huge_folder_stays_quick() {
    let mut w = Window::new("huge", &[]);
    let e = (0..100_000).map(|i| Entry { name: format!("File {i}.txt"), path: format!("x\\File {i}.txt"), size: i, mtime: Some(i as i64), ..Default::default() });
    let t = Instant::now();
    w.app.files = FileList::new(e.collect(), (Sort::Name, true), false, false);
    let sorted = t.elapsed();
    w.app.act(Action::SelectAll);
    let t = Instant::now();
    for _ in 0..20 {
        w.input(RawInput { events: vec![plain(Key::PageDown)], ..Default::default() });
    }
    let frame = t.elapsed() / 20;
    println!("sorting {sorted:?}, one frame {frame:?}");
    assert!(frame < Duration::from_millis(200));
}

#[test]
fn another_pc_and_its_new_code() {
    let mut w = Window::new("link", &["shared/deep/report.txt", "shared/a.txt", "to/x.txt"]);
    let shared = w.root.join("shared");
    let share = |port, code: &str| Server::start(shared.as_path(), true, code, [127, 0, 0, 1].into(), port).unwrap();
    let code = link::new_code();
    let server = share(0, &code);
    let port = server.addr.port();
    let p = Profile { name: "Laptop".into(), kind: Kind::Zipline, host: "127.0.0.1".into(), port, ..Default::default() };
    let id = p.id.clone();
    // Not remembered, so nothing is written to the password store of the system.
    w.app.answer(Answer::Connect { profile: p, password: code, remember: false });
    w.settle();
    assert_eq!((w.app.dir.as_str(), w.app.place().as_str()), ("/", "Laptop"));
    assert_eq!(w.app.crumbs(), [("Laptop".to_string(), "/".to_string())]);
    w.search("report");
    w.app.act(Action::SelectAll);
    w.app.act(Action::Copy);
    w.open("to");
    w.app.act(Action::Paste);
    w.settle();
    assert_eq!(w.read("to/report.txt"), "shared/deep/report.txt");

    // Back uses the open connection, and files go the other way as well.
    w.select(&["to/x.txt"]);
    w.app.act(Action::Cut);
    w.app.act(Action::Back);
    w.settle();
    assert_eq!(w.app.place(), "Laptop");
    w.app.act(Action::Paste);
    w.settle();
    assert_eq!((w.names("shared"), w.names("to")), (vec!["a.txt".to_string(), "deep".into(), "x.txt".into()], vec!["report.txt".to_string()]));

    drop(server);
    let _server = share(port, &link::new_code());
    w.app.act(Action::Open("/deep".into()));
    w.settle();
    assert!(matches!(&w.app.dialog, Some(Dialog::Connection(f)) if f.error.is_some() && f.profile.id == id));
    w.app.answer(Answer::Delete(id));
    w.settle();
    assert_eq!((w.app.place().as_str(), w.app.dir.as_str()), ("This PC", ""));
    assert!(w.app.history.iter().all(|h| h.conn.is_none()));
}

#[test]
fn computers_nearby_only_need_the_code() {
    let mut w = Window::new("nearby", &[]);
    let n = |port| Nearby { name: "Server".into(), address: [192, 168, 1, 20].into(), port, windows: false };
    let saved = [Profile { kind: Kind::Zipline, host: "192.168.1.20".into(), ..Default::default() }];
    assert!(n(link::PORT).is_saved(&saved) && !n(1234).is_saved(&saved));
    w.app.nearby = vec![n(1234)];
    w.app.act(Action::Edit(w.app.nearby[0].profile()));
    w.settle();
    w.send(vec![Event::Text("ABCDE".into())]);
    let Some(Dialog::Connection(f)) = &w.app.dialog else { panic!("no form") };
    assert_eq!((f.profile.host.as_str(), f.profile.port, f.password.as_str()), ("192.168.1.20", 1234, "ABCDE"));
}

#[test]
fn several_shared_folders_are_remembered_and_old_settings_load() {
    let mut w = Window::new("share", &[]);
    let old: Settings = serde_json::from_str(r#"{"share_folder":"C:\\a","options":{"move_files":true}}"#).unwrap();
    assert!(old.share_more.is_empty());
    w.app.settings.share_folder = "a".into();
    w.app.settings.share_more = vec!["b".into()];
    assert_eq!(w.app.share_folders(), ["a", "b"]);
}

#[test]
fn resting_on_a_folder_shows_how_big_it_is() {
    let mut w = Window::new("hover", &["dir/a.txt", "dir/sub/deep/b.txt", "z.txt"]);
    let bytes = "dir/a.txt".len() + "dir/sub/deep/b.txt".len();
    // The first row is the folder.
    let row = (0..700).step_by(4).map(|y| pos2(400.0, y as f32)).find(|&p| {
        w.send(vec![Event::PointerMoved(p)]);
        w.send(vec![Event::PointerButton { pos: p, button: PointerButton::Primary, pressed: true, modifiers: Modifiers::NONE }]);
        w.send(vec![Event::PointerButton { pos: p, button: PointerButton::Primary, pressed: false, modifiers: Modifiers::NONE }]);
        w.selected() == ["dir"]
    });
    let at = row.expect("the folder can be clicked");
    let end = Instant::now() + Duration::from_secs(10);
    let mut time = 100.0;
    // Tooltips only come when the mouse has moved there and then rests.
    w.input(RawInput { time: Some(time), events: vec![Event::PointerMoved(at + vec2(3.0, 0.0))], ..Default::default() });
    let path = w.path("dir");
    while w.app.files.counter.known(&path).is_none() {
        assert!(Instant::now() < end, "the folder was not counted");
        time += 1.0;
        w.input(RawInput { time: Some(time), ..Default::default() });
        std::thread::sleep(Duration::from_millis(5));
    }
    let c = w.app.files.counter.known(&path).unwrap();
    assert_eq!((c.files, c.folders, c.bytes as usize, c.skipped), (2, 2, bytes, 0));
}

#[test]
fn renaming_and_deleting() {
    let mut w = Window::new("change", &["a.txt", "b.txt", "dir/sub/c.txt", "dir/d.txt"]);
    w.select(&["a.txt"]);
    w.send(vec![plain(Key::F2)]);
    assert!(matches!(&w.app.dialog, Some(Dialog::Rename { name, .. }) if name == "a.txt"));
    let wait = |w: &mut Window| {
        let end = Instant::now() + Duration::from_secs(10);
        while w.app.renaming.is_some() || matches!(w.app.dialog, Some(Dialog::Deleting(_))) {
            assert!(Instant::now() < end);
            w.input(RawInput::default());
            std::thread::sleep(Duration::from_millis(5));
        }
        w.settle();
    };
    w.app.answer(Answer::Rename("b.txt".into()));
    wait(&mut w);
    assert!(w.notice().contains("already something with this name"));
    assert_eq!(w.names(""), ["a.txt", "b.txt", "dir"]);
    w.app.act(Action::Rename);
    w.app.answer(Answer::Rename("A.TXT".into()));
    wait(&mut w);
    assert_eq!((w.names(""), w.selected()), (vec!["A.TXT".to_string(), "b.txt".into(), "dir".into()], vec!["A.TXT".to_string()]));

    // Nothing happens before the question is answered.
    w.select(&["dir"]);
    w.send(vec![plain(Key::Delete)]);
    assert!(matches!(&w.app.dialog, Some(Dialog::Delete { items, .. }) if items.len() == 1));
    w.send(vec![plain(Key::Escape)]);
    assert!(w.app.dialog.is_none() && w.names("").len() == 3);
    w.app.act(Action::Delete { forever: true });
    w.input(RawInput::default());
    w.app.answer(Answer::DeleteItems);
    wait(&mut w);
    assert_eq!((w.names(""), w.app.files.len()), (vec!["A.TXT".to_string(), "b.txt".into()], 2));

    w.select(&["A.TXT"]);
    w.app.act(Action::CopyPath);
    w.input(RawInput::default());
    assert_eq!(w.copied, w.path("A.TXT"));
    w.app.act(Action::Properties);
    w.input(RawInput::default());
    assert!(matches!(w.app.dialog, Some(Dialog::Properties { .. })));
    w.app.dialog = None;
    // Drives stay what they are.
    w.app.act(Action::Local(String::new()));
    w.settle();
    w.app.list().select_all();
    w.app.act(Action::Delete { forever: true });
    assert!(w.app.dialog.is_none() && w.notice().contains("Drives"));
}

#[test]
fn space_shows_a_quick_preview() {
    let mut w = Window::new("preview", &["a.txt", "b.txt", "dir/c.txt", "e.bin"]);
    image::RgbImage::new(40, 30).save(w.root.join("d.png")).unwrap();
    fs::write(w.root.join("e.bin"), [0; 99]).unwrap();
    w.send(vec![plain(Key::F5)]);
    let space = || vec![plain(Key::Space), Event::Text(" ".into())];
    w.select(&["a.txt"]);
    w.send(space());
    assert!(w.app.quick_look);
    assert_eq!(w.previewed(), "text a.txt");
    // The arrow keys go on to the next file.
    w.send(vec![plain(Key::ArrowDown)]);
    assert_eq!((w.previewed().as_str(), w.app.quick_look), ("text b.txt", true));
    w.send(vec![plain(Key::ArrowDown)]);
    assert_eq!(w.previewed(), "picture 40x30");
    w.send(vec![plain(Key::ArrowDown)]);
    assert_eq!(w.previewed(), "There is no preview for this type of file");
    w.send(vec![plain(Key::Escape)]);
    assert!(!w.app.quick_look);
    w.select(&["dir"]);
    w.send(space());
    assert!(w.app.quick_look);
    w.send(space());
    assert!(!w.app.quick_look);
    // A name with a space can still be typed.
    w.send(vec![Event::Text("b".into()), Event::Text(" ".into())]);
    assert!(!w.app.quick_look);
}

#[test]
fn columns_show_the_way_and_what_is_next() {
    let mut w = Window::new("columns", &["a.txt", "dir/sub/deep/x.txt", "dir/y.txt", "other/z.txt"]);
    // Room for all columns, so that everything can be clicked.
    w.width = 6000.0;
    w.app.act(Action::Columns(true));
    assert!(Settings::load().columns, "it is remembered");
    w.select(&["dir"]);
    w.settle();
    // Right goes into the folder, left goes back out.
    w.send(vec![plain(Key::ArrowRight)]);
    assert_eq!((w.app.dir.clone(), w.selected()), (w.path("dir"), vec!["sub".to_string()]));
    w.send(vec![plain(Key::ArrowRight)]);
    assert_eq!((w.app.dir.clone(), w.selected()), (w.path("dir/sub"), vec!["deep".to_string()]));
    w.send(vec![plain(Key::ArrowLeft)]);
    assert_eq!((w.app.dir.clone(), w.selected()), (w.path("dir"), vec!["sub".to_string()]));
    // A file in the column next to it.
    w.click_side("deep");
    assert_eq!((w.app.dir.clone(), w.selected()), (w.path("dir/sub"), vec!["deep".to_string()]));
    // One on the way here.
    w.click_side("y.txt");
    assert_eq!((w.app.dir.clone(), w.selected()), (w.path("dir"), vec!["y.txt".to_string()]));
    assert_eq!(w.previewed(), "text dir/y.txt");
    // Right does nothing on a file.
    w.send(vec![plain(Key::ArrowRight)]);
    assert_eq!(w.app.dir, w.path("dir"));

    // Copying works as in the list, and the columns show the result.
    w.send(vec![Event::Copy]);
    w.click_side("other");
    assert!(w.app.clipboard.is_some());
    assert_eq!((w.app.dir.clone(), w.selected()), (w.path(""), vec!["other".to_string()]));
    w.send(vec![plain(Key::ArrowRight)]);
    assert_eq!(w.app.dir, w.path("other"));
    w.send(vec![Event::Paste(String::new())]);
    assert_eq!(w.names("other"), ["y.txt", "z.txt"], "{}", w.notice());
    assert_eq!(w.app.files.len(), 2);
    w.app.act(Action::Columns(false));
    w.settle();
}
