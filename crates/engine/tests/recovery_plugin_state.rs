//! What an installed plugin's own editor changed is unsaved work, and the recovery copy has it. Its own process: the plugin loader and the data folder are set once for the process.

use std::sync::atomic::{AtomicU8, Ordering};

use loopcraft_audio::hosted::{self, Loader, Note, Transport};
use loopcraft_engine::{Session, autosave};
use loopcraft_project::{Hosted, Plugin, Project};
use serde_json::json;

/// What the plugin's editor is set to: the whole of its state.
static KNOB: AtomicU8 = AtomicU8::new(1);

struct Synth;

impl hosted::Plugin for Synth {
    fn process(&mut self, _: &[Note], _: &Transport, _: &mut [f32], _: &mut [f32]) {}
    fn save(&mut self) -> Option<Vec<u8>> {
        Some(vec![KNOB.load(Ordering::Relaxed)])
    }
}

struct Loads;

impl Loader for Loads {
    fn load(&self, _: &Hosted, _: &[u8], _: f32, _: usize) -> Result<Box<dyn hosted::Plugin>, String> {
        Ok(Box::new(Synth))
    }
}

#[test]
fn what_a_plugins_own_editor_changed_is_unsaved_work_and_in_the_recovery_copy() {
    let root = std::env::temp_dir().join(format!("loopcraft-recovery-plugin-state-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    autosave::set_data_dir(root.clone());
    hosted::set_loader(Box::new(Loads));

    let mut project = Project::default();
    project.channels[0].plugin = Plugin::of_hosted(Hosted { id: "synth".into(), name: "Synth".into(), uid: 7, ..Hosted::default() }, true);
    let mut s = Session::new(project);
    let loaded = (0..500).any(|_| {
        let loaded = s.with_renderer(|r| r.hosts().get(7).is_some());
        if !loaded {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        loaded
    });
    assert!(loaded, "the plugin loads");
    let kept = || autosave::recovery().unwrap().hosted().next().map(Hosted::state_bytes);

    let saved = root.join("saved.loopproj");
    let path = json!({"path": saved.to_str().unwrap()});
    s.execute("file.save", &path).unwrap();
    assert!(!s.dirty && s.history().0.is_empty(), "the save took in the state, and is no edit");

    // Automation moves a plugin's state while the song only plays: no work of the user's.
    KNOB.store(2, Ordering::Relaxed);
    s.take_in_plugin_edits();
    assert!(!s.dirty && !s.autosave().unwrap() && autosave::recovery().is_none());
    // What its own editor changes is, though nothing else is unsaved.
    s.plugin_editor_shown(7);
    assert_eq!(s.project.hosted().next().map(Hosted::state_bytes), Some(vec![2]));
    s.take_in_plugin_edits();
    assert!(!s.dirty, "shown, and nothing changed in it");
    KNOB.store(3, Ordering::Relaxed);
    let revision = s.revision;
    s.take_in_plugin_edits();
    assert!(s.dirty && s.revision > revision && s.autosave().unwrap());
    assert_eq!(kept(), Some(vec![3]));

    // With other work unsaved too, the copy of before is behind.
    s.execute("file.save", &path).unwrap();
    assert!(!s.dirty && autosave::recovery().is_none());
    s.execute("transport.tempo", &json!({"bpm": 99})).unwrap();
    assert!(s.autosave().unwrap());
    KNOB.store(4, Ordering::Relaxed);
    assert!(!s.autosave().unwrap(), "no command changed the project");
    assert_eq!(kept(), Some(vec![3]));
    s.take_in_plugin_edits();
    assert!(s.autosave().unwrap());
    assert_eq!(kept(), Some(vec![4]));
    s.take_in_plugin_edits();
    assert!(!s.autosave().unwrap(), "nothing changed since");

    // The same song again: its editor stays open. A song without the plugin closes it.
    s.execute("file.save", &path).unwrap();
    s.execute("file.open", &path).unwrap();
    KNOB.store(5, Ordering::Relaxed);
    s.take_in_plugin_edits();
    assert!(s.dirty, "changed in the editor still open");
    s.execute("file.new", &json!({})).unwrap();
    s.execute("file.open", &path).unwrap();
    s.take_in_plugin_edits();
    assert!(!s.dirty, "not shown since");
    let _ = std::fs::remove_dir_all(&root);
}
