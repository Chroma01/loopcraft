//! The files that commands write, held to write roots ([`Session::hold_writes_to`]).

use std::path::{Path, PathBuf};

use craft_mcp::roots::Roots;
use loopcraft_dsp::AudioBuffer;
use serde_json::{Value, json};

use crate::{Session, autosave};

/// Every file in `dir`, with what is in it.
fn contents(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let paths = std::fs::read_dir(dir).unwrap().map(|file| file.unwrap().path()).filter(|path| path.exists());
    let mut files: Vec<_> = paths.flat_map(|path| if path.is_dir() { contents(&path) } else { vec![(path.clone(), std::fs::read(path).unwrap())] }).collect();
    files.sort();
    files
}

fn run(s: &mut Session, id: &str, p: Value) -> Value {
    s.execute(id, &p).unwrap_or_else(|e| panic!("{id} {p}: {e}"))
}

/// A sampler that a pattern on the first playlist track plays, saved in `dir`. Its sample is open in
/// the audio editor, with a marker and an edit that is not applied.
fn session(dir: &Path) -> Session {
    let mut s = Session::default();
    s.jobs.sliced = true;
    let sample = dir.join("pad.wav");
    let audio = AudioBuffer { sample_rate: 8000, channels: vec![(0..4000).map(|i| (i as f32 * 0.05).sin() * 0.5).collect()] };
    std::fs::write(&sample, loopcraft_audiofile::encode_wav(&audio, loopcraft_audiofile::WavFormat::Pcm24)).unwrap();
    let channel = run(&mut s, "channel.add", json!({"kind": "sampler", "sample": sample}))["channel"].clone();
    run(&mut s, "note.add", json!({"channel": channel, "key": 60, "start": 0, "len": 96}));
    run(&mut s, "playlist.addClip", json!({"pattern": 0, "track": 0, "start": 0}));
    run(&mut s, "file.save", json!({"path": dir.join("song.loopproj")}));
    run(&mut s, "file.exportZip", json!({"path": dir.join("song.zip")}));
    run(&mut s, "preset.save", json!({"channel": channel, "name": "Mine"}));
    run(&mut s, "audio.edit", json!({"channel": channel}));
    run(&mut s, "audio.op", json!({"op": "reverse"}));
    run(&mut s, "audio.marker", json!({"at": 2000}));
    s
}

/// Runs `id`, to its end where it goes on in the background.
fn finish(s: &mut Session, id: &str, p: Value) {
    run(s, id, p);
    while s.jobs.busy() {
        s.poll_jobs();
    }
    assert!(s.jobs.finished.iter().all(|ended| ended.result.is_ok()), "{id}: {:?}", s.jobs.finished);
}

#[test]
fn commands_write_only_in_the_write_roots() {
    let dir = autosave::data_dir().unwrap();
    let (inside, outside) = (dir.join("inside"), dir.join("outside"));
    let at = |name: &str| json!({"path": outside.join(name)});
    let in_background = json!({"background": true});
    let commands = [
        ("file.save", json!({})),
        ("file.save", at("new.loopproj")),
        ("file.saveAs", at("new.loopproj")),
        ("file.saveNewVersion", json!({})),
        ("file.saveAsTemplate", json!({"name": "Mine"})),
        ("file.export", at("new.wav")),
        ("file.export", json!({"path": outside.join("new.wav"), "background": true})),
        ("file.export", json!({"path": outside.join("stems"), "split": "channels"})),
        ("file.export", at("new.mid")),
        ("file.exportMidi", at("new.mid")),
        ("file.exportZip", at("new.zip")),
        ("file.exportData", at("data")),
        ("file.openZip", at("song.zip")),
        ("file.open", at("song.zip")),
        ("channel.saveState", at("new.loopchan")),
        ("mixer.saveState", at("new.loopmix")),
        ("preset.save", json!({"name": "Other"})),
        ("preset.rename", json!({"kind": "sampler", "from": "Mine", "name": "Other"})),
        ("preset.delete", json!({"kind": "sampler", "name": "Mine"})),
        ("script.save", json!({"name": "Mine", "text": "transport.play"})),
        ("audio.batch", json!({"folder": outside, "out": outside.join("processed"), "ops": ["normalize"]})),
        ("options.set", json!({"backup_folder": outside.join("backups")})),
        ("audio.commit", json!({})),
        ("audio.apply", json!({"op": "reverse"})),
        ("audio.edit", json!({"open": false})),
        ("audio.toPlaylist", json!({})),
        ("audio.markersToPads", json!({})),
        ("audio.markersToSlicer", json!({})),
        ("pattern.quickRender", json!({})),
        ("pattern.render", in_background.clone()),
        ("pattern.renderAndReplace", json!({})),
        ("playlist.consolidate", json!({"clips": [0]})),
        ("playlist.consolidate", json!({"clips": [0], "background": true})),
        ("playlist.freezeTrack", json!({"track": 0})),
        ("mixer.renderTracks", json!({"inserts": [0]})),
        ("mixer.renderTracks", json!({"inserts": [0], "background": true})),
    ];
    for (command, params) in commands {
        for held in [true, false] {
            std::fs::create_dir_all(&inside).unwrap();
            std::fs::create_dir_all(&outside).unwrap();
            let mut s = session(&outside);
            let (before, project) = (contents(&dir), s.project.clone());
            s.hold_writes_to(held.then(|| Roots::new(&[], std::slice::from_ref(&inside)).unwrap()));
            if held {
                // At once, also what would go on in the background.
                let refused = s.execute(command, &params).unwrap_err().to_string();
                assert!(refused.contains("outside the write root"), "{command} {params}: {refused}");
                assert!(contents(&dir) == before && s.project == project, "{command} {params}");
            } else {
                finish(&mut s, command, params.clone());
                assert!(contents(&dir) != before, "{command} {params}");
            }
            drop(s);
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }
}

/// A render under way is held to what it was started under, whatever is in force when it ends.
#[test]
fn a_background_render_keeps_its_write_roots() {
    let dir = autosave::data_dir().unwrap();
    let (inside, outside) = (dir.join("inside"), dir.join("outside"));
    for held in [true, false] {
        std::fs::create_dir_all(&inside).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let mut s = session(if held { &inside } else { &outside });
        let roots = || Some(Roots::new(&[], std::slice::from_ref(&inside)).unwrap());
        s.hold_writes_to(if held { roots() } else { None });
        run(&mut s, "playlist.consolidate", json!({"clips": [0], "background": true}));
        s.hold_writes_to(if held { None } else { roots() });
        // (Saved to another folder meanwhile.)
        s.path = Some(outside.join("song.loopproj").to_str().unwrap().to_owned());
        while s.jobs.busy() {
            s.poll_jobs();
        }
        assert_eq!((s.jobs.finished[0].result.is_err(), outside.join("recordings").exists()), (held, !held));
        assert_eq!(s.write_roots().is_none(), held);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

/// A take is held as what had it recorded was, though it begins later. Once begun it is kept.
#[test]
fn a_take_is_held_to_the_write_roots_it_was_asked_for_under() {
    let dir = autosave::data_dir().unwrap();
    let inside = dir.join("inside");
    std::fs::create_dir_all(&inside).unwrap();
    let mut s = Session { path: Some(dir.join("song.loopproj").to_str().unwrap().to_owned()), ..Session::default() };
    let roots = Some(Roots::new(&[], &[inside]).unwrap());
    let refused = |s: &Session| s.take_file().is_err_and(|e| e.to_string().contains("outside the write root"));
    s.hold_writes_to(roots.clone());
    assert!(refused(&s), "a measurement");
    s.hold_writes_to(None);
    run(&mut s, "options.recordAudio", json!({"on": true}));
    run(&mut s, "transport.record", json!({"on": true, "play": false}));
    // What begins it, with the song at a stop or playing.
    for (stopped, begin) in [(true, ("transport.play", json!({}))), (false, ("options.recordAudio", json!({"on": true})))] {
        for held in [true, false, true] {
            run(&mut s, "transport.stop", json!({}));
            if !stopped {
                run(&mut s, "options.recordAudio", json!({"on": false}));
                run(&mut s, "transport.play", json!({}));
            }
            s.hold_writes_to(if held { roots.clone() } else { None });
            run(&mut s, begin.0, begin.1.clone());
            s.hold_writes_to(if held { None } else { roots.clone() });
            run(&mut s, "transport.tempo", json!({"bpm": 120}));
            assert_eq!(refused(&s), held, "{}", begin.0);
        }
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Another project is open by the time it ends.
#[test]
fn a_take_that_was_begun_is_kept_in_the_write_roots() {
    let dir = autosave::data_dir().unwrap();
    let (inside, outside) = (dir.join("inside"), dir.join("outside"));
    for held in [true, false] {
        std::fs::create_dir_all(&inside).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let project_in = |folder: &Path| Some(folder.join("song.loopproj").to_str().unwrap().to_owned());
        let mut s = Session { path: project_in(&inside), ..Session::default() };
        s.hold_writes_to(held.then(|| Roots::new(&[], std::slice::from_ref(&inside)).unwrap()));
        let mut capture = s.take_file().unwrap();
        capture.begin(1, 8000);
        capture.write(&[0.5; 800]);
        s.hold_writes_to(None);
        s.path = project_in(&outside);
        let audio = capture.read().unwrap();
        let kept = s.commit_captured_take(audio, 0, &crate::recording::Take::default(), &mut capture).unwrap();
        let folder = if held { &inside } else { &outside };
        assert!(Path::new(kept["path"].as_str().unwrap()).starts_with(folder.join("recordings")), "held: {held}: {kept}");
        drop(capture);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

/// A name that a link has is taken, also where the link leads nowhere.
#[cfg(unix)]
#[test]
fn no_file_is_written_through_a_link() {
    let dir = autosave::data_dir().unwrap();
    let (inside, outside) = (dir.join("inside"), dir.join("outside"));
    let samples = inside.join("samples");
    let commands = [
        ("audio.commit", json!({})),
        ("audio.toPlaylist", json!({})),
        ("pattern.quickRender", json!({})),
        ("playlist.consolidate", json!({"clips": [0]})),
        ("mixer.renderTracks", json!({"inserts": [0]})),
        ("file.exportData", json!({"path": inside.join("data")})),
        ("audio.batch", json!({"folder": samples, "out": inside.join("processed"), "ops": ["normalize"]})),
    ];
    for (command, params) in commands {
        std::fs::create_dir_all(&samples).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let start = || {
            let s = session(&inside);
            std::fs::copy(inside.join("pad.wav"), samples.join("pad.wav")).unwrap();
            s
        };
        let mut s = start();
        let before = contents(&inside);
        finish(&mut s, command, params.clone());
        let made: Vec<_> = contents(&inside).into_iter().filter(|file| !before.contains(file)).map(|(path, _)| path).collect();
        assert!(!made.is_empty(), "{command}");
        for path in &made {
            std::fs::remove_file(path).unwrap();
            std::os::unix::fs::symlink(outside.join(path.file_name().unwrap()), path).unwrap();
        }
        s = start();
        s.hold_writes_to(Some(Roots::new(&[], std::slice::from_ref(&inside)).unwrap()));
        finish(&mut s, command, params);
        assert!(contents(&outside).is_empty() && made.iter().all(|path| path.is_symlink()), "{command}: {made:?}");
        drop(s);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
