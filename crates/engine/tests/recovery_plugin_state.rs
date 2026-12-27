//! The recovery copy written at exit keeps what an installed plugin's own editor changed since the
//! last one. Its own process: the plugin loader and the data folder are set once for the process.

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
fn the_recovery_copy_written_at_exit_has_a_plugins_last_state() {
    let root = std::env::temp_dir().join(format!("loopcraft-recovery-plugin-state-{}", std::process::id()));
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

    s.execute("transport.tempo", &json!({"bpm": 99})).unwrap();
    assert!(s.autosave().unwrap());
    KNOB.store(2, Ordering::Relaxed);
    assert!(!s.autosave().unwrap(), "no change to the project");
    assert_eq!(kept(), Some(vec![1]));
    assert!(s.autosave_on_exit().unwrap());
    assert_eq!(kept(), Some(vec![2]));
    assert!(!s.autosave_on_exit().unwrap(), "nothing changed since");
    let _ = std::fs::remove_dir_all(&root);
}
