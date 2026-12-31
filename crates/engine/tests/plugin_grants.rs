//! An installed plugin is native code in a file: for an agent it is loaded, and looked for, only in
//! the folders the agent may read. Its own process: the plugin loader is set once for the process.

use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use craft_mcp::roots::Roots;
use loopcraft_audio::hosted::{self, Loader, Note, Transport};
use loopcraft_engine::{Session, hosting, prefs, scope};
use loopcraft_project::{Format, Hosted, LEFT_OUT};
use serde_json::{Value, json};

struct Silent;

impl hosted::Plugin for Silent {
    fn process(&mut self, _: &[Note], _: &Transport, _: &mut [f32], _: &mut [f32]) {}
    fn save(&mut self) -> Option<Vec<u8>> {
        Some(vec![1])
    }
}

/// The plugin files loaded, in turn.
static LOADED: Mutex<Vec<String>> = Mutex::new(Vec::new());

struct Loads;

impl Loader for Loads {
    fn load(&self, plugin: &Hosted, _: &[u8], _: f32, _: usize) -> Result<Box<dyn hosted::Plugin>, String> {
        LOADED.lock().unwrap_or_else(PoisonError::into_inner).push(plugin.path.clone());
        Ok(Box::new(Silent))
    }
}

fn run(s: &mut Session, id: &str, p: Value) -> Value {
    s.execute(id, &p).unwrap_or_else(|e| panic!("{id} {p}: {e}"))
}

/// Waits until what the project plays is loaded, or was refused.
fn settle(s: &Session) {
    let done = (0..500).any(|_| {
        std::thread::sleep(std::time::Duration::from_millis(5));
        s.with_renderer(|r| r.hosts().fits(&s.project, r.sample_rate()))
    });
    assert!(done, "the plugins are loaded");
}

/// How often the plugin at `path` was loaded since this was last asked.
fn loads(s: &Session, path: &Path) -> usize {
    settle(s);
    let loaded = std::mem::take(&mut *LOADED.lock().unwrap_or_else(PoisonError::into_inner));
    loaded.iter().filter(|loaded| Path::new(loaded) == path).count()
}

fn found(path: &Path, instrument: bool) -> hosting::Found {
    let id = if instrument { "synth" } else { "verb" };
    serde_json::from_value(json!({"name": id, "vendor": "", "format": Format::Clap, "path": path, "id": id, "instrument": instrument})).unwrap()
}

/// A folder the agent may read and one it may not, with a plugin in each.
struct Folders {
    dir: PathBuf,
    read: PathBuf,
    near: PathBuf,
    far: PathBuf,
}

impl Folders {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("loopcraft-plugin-grants-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (read, other) = (dir.join("read"), dir.join("other"));
        let (near, far) = (read.join("near.clap"), other.join("far.clap"));
        for file in [&near, &far] {
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, "").unwrap();
        }
        Folders { dir, read, near, far }
    }

    fn agent(&self) -> Option<Roots> {
        Some(Roots::new(std::slice::from_ref(&self.read), std::slice::from_ref(&self.read)).unwrap())
    }

    /// The song `song.loopproj` with both plugins, each as an instrument and as an effect, and the
    /// saved states of the one outside.
    fn save(&self) -> Value {
        hosting::set_installed([&self.near, &self.far].into_iter().flat_map(|file| [found(file, true), found(file, false)]).collect());
        let mut user = Session::default();
        (0..4).for_each(|plugin| _ = run(&mut user, "plugin.addInstalled", json!({"plugin": plugin, "insert": 1})));
        run(&mut user, "channel.saveState", json!({"path": self.read.join("far.loopchan")}));
        run(&mut user, "mixer.saveState", json!({"insert": 1, "path": self.read.join("far.loopmix")}));
        let song = json!({"path": self.read.join("song.loopproj")});
        run(&mut user, "file.save", song.clone());
        assert_eq!(loads(&user, &self.far), 2);
        song
    }
}

#[test]
fn an_installed_plugin_is_loaded_for_an_agent_only_from_the_read_roots() {
    scope::isolate();
    hosted::set_loader(Box::new(Loads));
    let folders = Folders::new();
    let (song, far) = (folders.save(), &folders.far);

    // Left out of the project that the agent opens, for whoever acts next, until the user opens it.
    let row = Session::default().project.channels.len() + 1;
    let next: [(&str, Value); 9] = [
        ("transport.tempo", json!({"bpm": 99})),
        ("channel.clone", json!({"channel": row})),
        ("channel.remove", json!({"channel": row})),
        ("edit.undo", json!({})),
        ("mixer.copyEffect", json!({"insert": 1, "slot": 1})),
        ("mixer.pasteEffect", json!({"insert": 2})),
        ("mixer.addEffect", json!({"insert": 1, "kind": "delay"})),
        ("edit.undo", json!({})),
        ("file.export", json!({"path": folders.read.join("song.wav")})),
    ];
    for held in [true, false] {
        let mut s = Session::default();
        s.hold_to(folders.agent());
        let opened = run(&mut s, "file.open", song.clone());
        assert_eq!(opened["warnings"].to_string().matches("far.clap is outside the read root").count(), 1, "{opened}");
        s.hold_to(if held { folders.agent() } else { None });
        assert!(Path::new(&s.project.channels[row].plugin.hosted.as_ref().unwrap().path) == far);
        assert_eq!(loads(&s, &folders.near), 2, "the one in the read root plays");
        for (command, params) in &next {
            run(&mut s, command, params.clone());
            assert_eq!(loads(&s, far), 0, "held: {held}, {command}");
        }
        s.with_renderer(|r| r.set_sample_rate(32000.0));
        run(&mut s, "transport.tempo", json!({"bpm": 100}));
        assert_eq!(loads(&s, far), 0, "held: {held}, at another rate");
        let refused = s.project.hosted().filter(|hosted| Path::new(&hosted.path) == far);
        assert!(refused.map(|hosted| s.with_renderer(|r| r.hosts()).failure(hosted.uid).map(str::to_string)).all(|why| why.as_deref() == Some(LEFT_OUT)));
        // Saved, it still names them.
        run(&mut s, "file.save", json!({"path": folders.read.join("again.loopproj")}));
        s.hold_to(None);
        run(&mut s, "file.open", json!({"path": folders.read.join("again.loopproj")}));
        assert!(loads(&s, far) >= 2, "held: {held}");
        run(&mut s, "file.new", json!({}));
        run(&mut s, "mixer.pasteEffect", json!({"insert": 2}));
        assert_eq!(loads(&s, far), 1, "held: {held}, pasted by the user into another project");
    }

    // Without its folder it would be looked for where the system keeps its libraries.
    let mut named = std::fs::read_to_string(folders.read.join("song.loopproj")).unwrap();
    named = named.replace(&json!(far).to_string(), "\"far.clap\"");
    std::fs::write(folders.read.join("named.loopproj"), named).unwrap();
    let mut s = Session::default();
    s.hold_to(Some(Roots::new(&[std::env::current_dir().unwrap(), folders.read.clone()], &[]).unwrap()));
    let opened = run(&mut s, "file.open", json!({"path": folders.read.join("named.loopproj")}));
    assert_eq!(opened["warnings"].to_string().matches("far.clap is outside the read roots").count(), 1, "{opened}");
    assert_eq!((loads(&s, Path::new("far.clap")), s.project.hosted().filter(|hosted| hosted.path == "far.clap").count()), (0, 2));

    // Other commands do not bring it in, unless the project of the user plays it already.
    let commands = [
        ("plugin.addInstalled", json!({"plugin": 2})),
        ("plugin.addInstalled", json!({"plugin": 3, "insert": 2})),
        ("channel.loadState", json!({"channel": 0, "path": folders.read.join("far.loopchan")})),
        ("mixer.loadState", json!({"insert": 2, "path": folders.read.join("far.loopmix")})),
    ];
    for (command, params) in commands {
        for (held, open) in [(true, false), (true, true), (false, false)] {
            let case = format!("{command} {params}, held: {held}, open: {open}");
            let mut s = Session::default();
            if open {
                run(&mut s, "file.open", song.clone());
            }
            loads(&s, far);
            s.hold_to(if held { folders.agent() } else { None });
            let before = s.project.clone();
            let result = s.execute(command, &params);
            if held && !open {
                assert!(result.unwrap_err().to_string().contains("outside the read root") && s.project == before, "{case}");
            } else {
                assert!(result.is_ok(), "{case}: {result:?}");
            }
            assert_eq!(loads(&s, far) > 0, !held || open, "{case}");
        }
    }

    plugins_are_looked_for_only_where_the_agent_may_read(&folders);
    std::fs::remove_dir_all(&folders.dir).unwrap();
}

/// The folders each look for installed plugins was given.
static LOOKED: Mutex<Vec<Vec<String>>> = Mutex::new(Vec::new());

fn plugins_are_looked_for_only_where_the_agent_may_read(folders: &Folders) {
    hosting::set_scanner(Box::new(|folders| LOOKED.lock().unwrap_or_else(PoisonError::into_inner).push(folders)));
    let looks = || std::mem::take(&mut *LOOKED.lock().unwrap_or_else(PoisonError::into_inner));
    let set = || prefs::stored().workspace.plugin_folders;
    let (inside, outside) = (folders.read.to_str().unwrap(), folders.dir.join("other"));
    let outside = outside.to_str().unwrap();
    let mut s = Session::default();
    for (command, name) in [("plugin.folders", "add"), ("plugin.addFolder", "path"), ("options.set", "plugin_folders")] {
        let params = |folder: &str| if command == "options.set" { json!({name: [outside, folder]}) } else { json!({name: folder}) };
        s.hold_to(None);
        run(&mut s, "options.set", json!({"plugin_folders": [outside]}));
        s.hold_to(folders.agent());
        let missing = folders.dir.join("missing");
        for folder in [folders.dir.to_str().unwrap(), missing.to_str().unwrap()] {
            let refused = s.execute(command, &params(folder)).unwrap_err().to_string();
            assert!(refused.contains("outside the read root"), "{command}: {refused}");
        }
        assert_eq!(set(), [outside], "{command}");
        run(&mut s, command, params(inside));
        assert_eq!(set(), [outside, inside], "{command}: what the user has set stays");
        run(&mut s, "plugin.folders", json!({"remove": outside}));
        assert!(s.execute("plugin.rescan", &json!({})).is_err() && looks().is_empty(), "{command}");
        s.hold_to(None);
        run(&mut s, "plugin.rescan", json!({}));
        assert_eq!(looks(), [[inside]], "{command}");
    }
}
