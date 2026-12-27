//! Crash recovery. While a project has unsaved changes, the session keeps a copy in the user's
//! data folder; a clean save, a clean exit or a new project removes it. If the copy is still there
//! at start-up, the last session crashed or was closed without asking, and its work can be
//! recovered. Each session writes copies of its own, also of work it recovered, and removes another's
//! only once the work in it was recovered or discarded. So work that was offered and not answered
//! stays, and two windows that recover the same work each keep what they make of it. A copy is
//! written once, under a name of its own ([`fresh`]): newer work goes into a new file before the old
//! one is removed, so to remove a file is never to remove what was written since. Each changed
//! copy of a project that has a file is also kept among its backups (see [`crate::workspace`]).

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use loopcraft_project::{Project, VERSION};
use serde_json::{Value, json};

use crate::commands::{Command, cmd, no_history};
use crate::scope::{self, Scoped};
use crate::{Error, Result, Session};

pub const COMMANDS: &[Command] = &[
    no_history(cmd("file.recover", "Recover unsaved work", "", "", "", |s, _| {
        let (copy, project) =
            s.recovery_copy().and_then(|(copy, project)| Some((copy, project?))).ok_or_else(|| Error::NotFound("nothing to recover".into()))?;
        // The copy being recovered stays on disk until the work has a new one, even when this session wrote it.
        (s.autosaved, s.copy) = (None, None);
        let mut project = project;
        give_new_uids(&mut project, &s.project);
        let mut warnings = s.replace_project(project, None);
        // Recovered work has never been saved anywhere the user chose.
        s.dirty = true;
        // It gets a copy of this session's own: another window may be recovering the same work.
        if let Err(e) = s.write_copy() {
            warnings.push(format!("The recovered work has no new recovery copy yet: {e}"));
        }
        if copy.whole {
            match s.copy {
                Some(_) => s.remove_copy(copy),
                // Until one can be written, the recovered copy is this session's.
                None => s.copy = Some(copy),
            }
        }
        Ok(json!({"warnings": warnings}))
    })),
    cmd("file.discardRecovery", "Discard recovered work", "", "", "", |s, _| {
        if let Some((copy, _)) = s.recovery_copy() {
            // This session's next copy finds itself a name again: another may have taken this one.
            s.copy.take_if(|own| *own == copy);
            s.remove_copy(copy);
        }
        Ok(Value::Null)
    }),
];

static DATA_DIR: Scoped<Option<PathBuf>> = Scoped::new();

/// Overrides the folder the recovery copy is kept in (portable installs, tests).
pub fn set_data_dir(dir: PathBuf) {
    DATA_DIR.with(|data| *data = Some(dir));
}

/// Where the recovery copy lives: the folder given to [`set_data_dir`], else the platform's
/// per-user data folder.
/// LoopCraft's per-user data folder.
pub(crate) fn data_dir() -> Option<PathBuf> {
    let var = |name: &str| std::env::var_os(name).filter(|v| !v.is_empty()).map(PathBuf::from);
    DATA_DIR
        .with(|data| data.clone())
        // A test never touches the real user folder, nor another test's.
        .or_else(scope::folder)
        .or_else(|| var("LOCALAPPDATA").map(|d| d.join("LoopCraft")))
        .or_else(|| var("XDG_DATA_HOME").map(|d| d.join("loopcraft")))
        .or_else(|| {
            var("HOME").map(|h| if cfg!(target_os = "macos") { h.join("Library/Application Support/LoopCraft") } else { h.join(".local/share/loopcraft") })
        })
}

/// A path in `dir` for a new recovery copy, under a name that no copy had before: by chance, so that
/// sessions need not agree on it.
fn fresh(dir: &Path) -> PathBuf {
    let by_chance = || dir.join(format!("autosave-{}.loopproj", RandomState::new().build_hasher().finish() as u32));
    std::iter::repeat_with(by_chance).find(|path| !path.exists()).unwrap_or_else(by_chance)
}

/// Whether a file of this name is a recovery copy: one [`fresh`] named, or `autosave.loopproj` of an earlier LoopCraft.
fn is_copy(file: &str) -> bool {
    let number = file.strip_prefix("autosave").and_then(|rest| rest.strip_suffix(".loopproj"));
    number.is_some_and(|n| n.is_empty() || n.strip_prefix('-').is_some_and(|n| n.parse::<u32>().is_ok()))
}

/// A recovery copy as a session wrote or read it.
#[derive(Clone, PartialEq)]
pub(crate) struct RecoveryCopy {
    path: PathBuf,
    /// This LoopCraft knows all that is in it. One of a later build may hold more, and then stays
    /// for that build when its work is recovered here.
    whole: bool,
}

impl RecoveryCopy {
    /// Whether another session has not removed it.
    fn is_there(&self) -> bool {
        self.path.exists()
    }

    /// Removes the file; whether it is gone, by this or another session.
    fn remove(&self) -> bool {
        std::fs::remove_file(&self.path).is_ok() || !self.is_there()
    }
}

/// Reads a recovery copy. One of a newer LoopCraft that this one can read only in part is not
/// offered: it may be the only copy with everything in it, and stays for the newer one.
fn read(path: PathBuf) -> Option<(RecoveryCopy, Project)> {
    let bytes = crate::read_file(&path).ok()?;
    let project: Project = serde_json::from_slice(&bytes).ok()?;
    let whole = project.version < VERSION || knows_all(&bytes, &project);
    (whole || project.version == VERSION).then_some((RecoveryCopy { path, whole }, project))
}

/// Whether `project`, read from `bytes`, has every field that is in them.
fn knows_all(bytes: &[u8], project: &Project) -> bool {
    fn within(file: &Value, known: &Value) -> bool {
        match (file, known) {
            (Value::Object(file), Value::Object(known)) => {
                file.iter().all(|(key, value)| value.is_null() || known.get(key).is_some_and(|known| within(value, known)))
            }
            (Value::Array(file), Value::Array(known)) => file.len() == known.len() && file.iter().zip(known).all(|(file, known)| within(file, known)),
            _ => true,
        }
    }
    match (serde_json::from_slice(bytes), serde_json::to_value(project)) {
        (Ok(file), Ok(known)) => within(&file, &known),
        _ => false,
    }
}

/// When the file at `path` was last written, if it is there and the file system can tell.
fn written(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

/// The newest recovery copy that can be read.
fn newest() -> Option<(RecoveryCopy, Project)> {
    let files = std::fs::read_dir(data_dir()?).ok()?.flatten().filter(|file| file.file_name().to_str().is_some_and(is_copy));
    let mut copies: Vec<_> = files.map(|file| (written(&file.path()), file.path())).collect();
    copies.sort();
    copies.into_iter().rev().find_map(|(_, path)| read(path))
}

/// The project left behind by a session that crashed or was closed without asking, if any: the newest.
pub fn recovery() -> Option<Project> {
    Some(newest()?.1)
}

/// Gives the installed plugins of `project` uids that none of `open` has: under the uid of one that
/// is loaded, that copy would play on with its own settings, and the next save would write those.
fn give_new_uids(project: &mut Project, open: &Project) {
    let free = (1..).filter(|uid| open.hosted().all(|loaded| loaded.uid != *uid));
    for (hosted, uid) in project.hosted_mut().zip(free) {
        hosted.uid = uid;
    }
}

impl Session {
    /// The work to offer at start-up, and how long ago its copy was written: zero when the file
    /// system keeps no time for it, or the clock is behind that time. `file.recover` and
    /// `file.discardRecovery` go on to act on this copy, whatever other sessions do with the file meanwhile.
    pub fn offer_recovery(&mut self) -> Option<(Project, Duration)> {
        let (copy, project) = newest()?;
        let written = written(&copy.path);
        self.offered = Some((copy, project.clone()));
        // The clock is read only once the file has a time, so a target without files never reads it.
        Some((project, written.and_then(|at| SystemTime::now().duration_since(at).ok()).unwrap_or_default()))
    }

    /// The copy a recovery command is about, and the project in it if it can be read: the one
    /// offered, then this session's own, then the newest.
    fn recovery_copy(&mut self) -> Option<(RecoveryCopy, Option<Project>)> {
        if let Some((copy, project)) = self.offered.take() {
            return Some((copy, Some(project)));
        }
        if let Some(copy) = self.copy.clone() {
            let project = read(copy.path.clone()).map(|(_, project)| project);
            return Some((copy, project));
        }
        newest().map(|(copy, project)| (copy, Some(project)))
    }

    /// Removes this session's recovery copy, if it wrote one (after a save, on a clean
    /// exit). A copy that was offered and not answered stays for the next start.
    pub fn clear_autosave(&mut self) {
        self.autosaved = None;
        if let Some(copy) = self.copy.take() {
            self.remove_copy(copy);
        }
    }

    /// Removes `copy`, and those that another program (a virus scanner) held on to before. One that
    /// can't be removed until the session ends is offered at the next start.
    fn remove_copy(&mut self, copy: RecoveryCopy) {
        self.stale_copies.push(copy);
        self.stale_copies.retain(|copy| !copy.remove());
    }

    /// Writes the recovery copy if the project has unsaved changes it doesn't hold yet. Hosts
    /// call this every few seconds; it returns whether it wrote.
    pub fn autosave(&mut self) -> Result<bool> {
        let held = self.autosaved == Some(self.revision) && self.copy.as_ref().is_some_and(RecoveryCopy::is_there);
        if !self.dirty || held {
            return Ok(false);
        }
        crate::hosting::store_states(self);
        self.write_copy()
    }

    /// The own editor of the installed plugin `uid` is shown: what it changes is unsaved work, though
    /// no command changed it ([`Self::take_in_plugin_edits`]). What automation changed before is not.
    pub fn plugin_editor_shown(&mut self, uid: u64) {
        if !self.shown_editors.contains(&uid) {
            crate::hosting::store_states(self);
            self.shown_editors.insert(uid);
        }
    }

    /// Forgets the shown editors but those of plugins that the project before this one, `before`,
    /// has too: the loaded copy of such a plugin plays on, and its editor stays open.
    pub(crate) fn keep_shown_editors(&mut self, before: &Project) {
        let plugin = |project: &Project, uid| project.hosted().find(|h| h.uid == uid).map(|h| (h.format, h.path.clone(), h.id.clone()));
        let project = &self.project;
        self.shown_editors.retain(|uid| plugin(project, *uid).is_some_and(|now| plugin(before, *uid) == Some(now)));
    }

    /// Takes into the project what installed plugins hold by now, for a host about to ask whether to
    /// save or to close. A change made in a plugin's own editor makes a revision of its own.
    pub fn take_in_plugin_edits(&mut self) {
        if self.shown_editors.is_empty() {
            return;
        }
        let before = self.project.clone();
        crate::hosting::store_states(self);
        if self.edited_in_plugins(&before) {
            self.revision += 1;
        }
    }

    /// The project took in the state of its plugins, which was that of `before`. No revision: a drag
    /// under way goes by that, and the timed copy takes them in too.
    pub(crate) fn plugin_states_changed(&mut self, before: &Project) {
        // The recovery copy has the states of before.
        self.autosaved = None;
        self.dirty |= self.edited_in_plugins(before);
    }

    /// Whether a plugin's state is another than in `before`, and its own editor was shown. The state
    /// of one whose editor was not is no work: automation moves it when the song only plays.
    fn edited_in_plugins(&self, before: &Project) -> bool {
        let mut states = before.hosted().zip(self.project.hosted());
        states.any(|(was, is)| was.state != is.state && self.shown_editors.contains(&is.uid))
    }

    fn write_copy(&mut self) -> Result<bool> {
        let dir = data_dir().ok_or_else(|| Error::Io("no user data folder for the recovery copy".into()))?;
        let io = |e: std::io::Error| Error::Io(format!("{}: {e}", dir.display()));
        std::fs::create_dir_all(&dir).map_err(io)?;
        let path = fresh(&dir);
        let io = |e: std::io::Error| Error::Io(format!("{}: {e}", path.display()));
        let json = serde_json::to_vec(&*self.project).map_err(|e| Error::Io(e.to_string()))?;
        let written = craft_atomic::atomic_write(&path, &json).map_err(io);
        // The last copy goes only now that the work has another. (The file can be there though the
        // write failed: its folder could not be flushed.)
        if path.exists()
            && let Some(last) = self.copy.replace(RecoveryCopy { path, whole: true })
        {
            self.remove_copy(last);
        }
        written?;
        self.autosaved = Some(self.revision);
        // A named project also keeps each changed copy among its backups, stamped with the time it
        // is written there. From the bytes in hand: another session may have removed the file.
        if let Some(project) = &self.path
            && let Err(e) = crate::workspace::keep_backup(project, None, |part| std::fs::write(part, &json))
        {
            // Any revision but this one: the next interval tries again, and a save still clears the copy.
            self.autosaved = Some(self.revision.wrapping_sub(1));
            return Err(Error::Io(format!("no backup: {e}")));
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One test: the data folder is process-global state.
    #[test]
    fn unsaved_work_survives_and_clean_ends_leave_nothing() {
        // The crate's tests share one per-process data folder; this test owns the recovery copy in it.
        let dir = data_dir().unwrap();
        std::fs::create_dir_all(&dir).unwrap();
        let mut s = Session::default();
        assert!(!s.autosave().unwrap(), "nothing to save for a clean project");
        assert!(recovery().is_none() && s.execute("file.recover", &json!({})).is_err());

        s.execute("transport.tempo", &json!({"bpm": 99})).unwrap();
        assert!(s.autosave().unwrap());
        assert!(!s.autosave().unwrap(), "unchanged since the last copy");
        s.execute("channel.step", &json!({"step": 3})).unwrap();
        assert!(s.autosave().unwrap());

        // The process "crashes": a new session finds the copy.
        let mut next = Session::default();
        assert_eq!(recovery().unwrap().tempo, 99.0);
        next.execute("file.recover", &json!({})).unwrap();
        assert!(next.dirty && next.project.patterns[0].step_on(1, 3) && next.path.is_none());

        // Saving cleans up; so does declining.
        let saved = dir.join("kept");
        next.execute("file.save", &json!({"path": saved.to_str().unwrap()})).unwrap();
        assert!(recovery().is_none());
        s.execute("transport.tempo", &json!({"bpm": 98})).unwrap();
        s.autosave().unwrap();
        s.execute("file.discardRecovery", &json!({})).unwrap();
        assert!(recovery().is_none());

        // Replacing the project (new, template, demo, open, revert) drops the discarded work's copy.
        s.execute("transport.tempo", &json!({"bpm": 97})).unwrap();
        assert!(s.autosave().unwrap());
        s.execute("file.new", &json!({})).unwrap();
        assert!(recovery().is_none() && s.autosaved.is_none());
        // Recovering this session's own copy keeps it on disk until the work is saved.
        s.execute("transport.tempo", &json!({"bpm": 96})).unwrap();
        assert!(s.autosave().unwrap());
        s.execute("file.recover", &json!({})).unwrap();
        assert_eq!(recovery().unwrap().tempo, 96.0);
        s.clear_autosave();

        std::fs::write(dir.join("autosave.loopproj"), b"{ damaged").unwrap();
        assert!(recovery().is_none(), "a damaged copy is ignored, not fatal");
        // A copy a newer LoopCraft left, with an instrument this one does not know, is left for that
        // one: neither offered nor discarded, and an older copy that can be read whole is offered.
        let mut newer = serde_json::to_value(Project::default()).unwrap();
        newer["version"] = json!(loopcraft_project::VERSION + 1);
        newer["channels"][0]["plugin"]["kind"] = json!("future-synth");
        newer["tempo"] = json!(95.0);
        std::fs::write(dir.join("autosave.loopproj"), serde_json::to_vec(&newer).unwrap()).unwrap();
        assert!(Project::from_json(&std::fs::read(dir.join("autosave.loopproj")).unwrap()).is_ok(), "File, Open reads it in part");
        let mut s = Session::default();
        assert!(s.offer_recovery().is_none() && s.execute("file.recover", &json!({})).is_err(), "the copy of a newer version is not offered");
        s.execute("file.discardRecovery", &json!({})).unwrap();
        let older = Project { tempo: 97.0, ..Project::default() };
        let second = dir.join("autosave-2.loopproj");
        std::fs::write(&second, serde_json::to_vec(&older).unwrap()).unwrap();
        let hour_ago = SystemTime::now() - Duration::from_secs(3600);
        std::fs::File::options().write(true).open(&second).unwrap().set_modified(hour_ago).unwrap();
        assert_eq!(s.offer_recovery().map(|(project, _)| project.tempo), Some(97.0), "the older copy that reads whole is offered");
        s.execute("file.discardRecovery", &json!({})).unwrap();
        assert!(!second.exists());
        assert_eq!(std::fs::read(dir.join("autosave.loopproj")).unwrap(), serde_json::to_vec(&newer).unwrap(), "the newer one's copy is untouched");
        // Nor is one with a field more that this one would drop unseen. When a later build of the same
        // version wrote it, it is offered, and stays for that build once its work is recovered.
        for (version, offered) in [(loopcraft_project::VERSION + 1, false), (loopcraft_project::VERSION, true)] {
            let mut later = serde_json::to_value(Project { tempo: 95.0, ..Project::default() }).unwrap();
            (later["version"], later["channels"][0]["future"]) = (json!(version), json!({"depth": 1}));
            std::fs::write(dir.join("autosave.loopproj"), serde_json::to_vec(&later).unwrap()).unwrap();
            let mut s = Session::default();
            assert_eq!(s.offer_recovery().is_some(), offered, "version {version}");
            if offered {
                s.execute("file.recover", &json!({})).unwrap();
                assert!(s.project.tempo == 95.0 && copies() == 2);
                s.clear_autosave();
            }
            assert_eq!(std::fs::read(dir.join("autosave.loopproj")).unwrap(), serde_json::to_vec(&later).unwrap());
        }
        std::fs::remove_file(dir.join("autosave.loopproj")).unwrap();
        std::fs::remove_file(saved.with_extension("loopproj")).unwrap();
    }

    /// How many recovery copies are in the data folder.
    fn copies() -> usize {
        std::fs::read_dir(data_dir().unwrap()).unwrap().flatten().filter(|file| file.file_name().to_str().is_some_and(is_copy)).count()
    }

    /// A session with unsaved work, at a tempo of its own, that has a recovery copy.
    fn working(bpm: f64) -> Session {
        let mut s = Session::default();
        work_on(&mut s, bpm);
        s
    }

    fn work_on(s: &mut Session, bpm: f64) {
        s.execute("transport.tempo", &json!({"bpm": bpm})).unwrap();
        assert!(s.autosave().unwrap());
    }

    fn tempo_kept(s: &Session) -> Option<f32> {
        s.copy.as_ref().and_then(|copy| read(copy.path.clone())).map(|(_, project)| project.tempo)
    }

    /// Whatever a copy is removed for, it is no newer work: that is never under the same name.
    #[test]
    fn no_two_copies_have_the_same_name() {
        let mut sessions = [working(91.0), working(92.0)];
        let mut names = std::collections::BTreeSet::new();
        for n in 0..50 {
            for s in &mut sessions {
                work_on(s, f64::from(100 + n));
                assert!(names.insert(s.copy.clone().unwrap().path), "used before");
            }
            assert_eq!(copies(), 2, "each session has only its last");
        }
        sessions.iter_mut().for_each(Session::clear_autosave);
        assert_eq!(copies(), 0);
    }

    #[test]
    fn a_copy_that_could_not_be_removed_goes_with_a_later_one() {
        let mut s = working(91.0);
        // A folder in its place: no file to remove.
        let held = s.copy.clone().unwrap().path;
        std::fs::remove_file(&held).unwrap();
        std::fs::create_dir(&held).unwrap();
        work_on(&mut s, 92.0);
        std::fs::remove_dir(&held).unwrap();
        std::fs::write(&held, serde_json::to_vec(&Project::default()).unwrap()).unwrap();
        assert_eq!(copies(), 2);
        s.clear_autosave();
        assert_eq!(copies(), 0);
    }

    #[test]
    fn a_late_answer_leaves_what_another_window_wrote_since() {
        for command in ["file.recover", "file.discardRecovery"] {
            for order in ["nothing written", "newer work of its window", "work of a third, once it was recovered"] {
                let mut open = working(91.0);
                let mut late = Session::default();
                assert_eq!(late.offer_recovery().unwrap().0.tempo, 91.0);
                let others: &mut [Session] = &mut match order {
                    "nothing written" => vec![],
                    "newer work of its window" => {
                        work_on(&mut open, 92.0);
                        vec![open]
                    }
                    _ => {
                        let mut second = Session::default();
                        second.offer_recovery().unwrap();
                        second.execute("file.recover", &json!({})).unwrap();
                        vec![second, working(93.0)]
                    }
                };
                late.execute(command, &json!({})).unwrap();
                assert!(others.iter().all(|s| s.copy.as_ref().is_some_and(RecoveryCopy::is_there)), "{command}, {order}");
                let recovered = command == "file.recover";
                assert_eq!(tempo_kept(&late), recovered.then_some(91.0), "{command}, {order}");
                assert_eq!(copies(), others.len() + usize::from(recovered), "{command}, {order}");
                others.iter_mut().chain([&mut late]).for_each(Session::clear_autosave);
            }
        }
    }

    #[test]
    fn windows_that_recover_the_same_work_keep_a_copy_each() {
        // Another window still has the work open, and two more were offered it.
        let mut open = working(91.0);
        let left = open.copy.clone().unwrap();
        let mut windows = [Session::default(), Session::default()];
        for window in &mut windows {
            assert_eq!(window.offer_recovery().unwrap().0.tempo, 91.0);
        }
        let [first, second] = &mut windows;

        // Both recover what they were shown, and what they go on to change stays apart.
        first.execute("file.recover", &json!({})).unwrap();
        assert!(copies() == 1 && !left.is_there(), "the work moved to the first window's copy");
        second.execute("file.recover", &json!({})).unwrap();
        assert!(first.project.tempo == 91.0 && second.project.tempo == 91.0 && copies() == 2);
        work_on(first, 92.0);
        work_on(second, 93.0);
        // The window that had the work open finds its copy gone, and writes another.
        assert!(open.autosave().unwrap() && !open.autosave().unwrap());
        assert_eq!(copies(), 3);

        // Each is recovered on its own, and goes with the window that keeps it.
        let mut tempos = Vec::new();
        for window in [first, second, &mut open] {
            tempos.push(tempo_kept(window).unwrap());
            window.clear_autosave();
        }
        assert_eq!(tempos, [92.0, 93.0, 91.0]);
        assert_eq!(copies(), 0);
    }

    #[test]
    fn recovered_work_that_gets_no_new_copy_keeps_the_one_it_came_from() {
        let mut crashed = Session::default();
        crashed.execute("transport.tempo", &json!({"bpm": 91})).unwrap();
        assert!(crashed.autosave().unwrap());
        let mut s = Session::default();
        s.offer_recovery().unwrap();
        // A folder that is a file: nothing can be written there.
        let (dir, blocked) = (data_dir().unwrap(), data_dir().unwrap().join("blocked"));
        std::fs::write(&blocked, b"").unwrap();
        set_data_dir(blocked);
        let warnings = s.execute("file.recover", &json!({})).unwrap()["warnings"].clone();
        set_data_dir(dir);
        assert!(s.project.tempo == 91.0 && warnings[0].as_str().unwrap().contains("no new recovery copy"), "{warnings}");
        assert_eq!(recovery().unwrap().tempo, 91.0);

        // The next one goes in its place, and it goes with the work once that is saved.
        s.execute("transport.tempo", &json!({"bpm": 92})).unwrap();
        assert!(s.autosave().unwrap());
        assert!(copies() == 1 && recovery().unwrap().tempo == 92.0);
        s.clear_autosave();
        assert_eq!(copies(), 0);
    }

    #[test]
    fn a_session_removes_and_replaces_no_copy_but_its_own() {
        // Two windows at once: each saves its own work, and the other's copy stays.
        let (mut first, mut second) = (working(91.0), working(92.0));
        first.clear_autosave();
        assert_eq!(recovery().unwrap().tempo, 92.0);
        second.clear_autosave();
        assert!(recovery().is_none());

        // Work left behind is offered and not answered; the session goes on to other work and crashes.
        let left = working(93.0).copy.unwrap().path;
        let hour_ago = SystemTime::now() - Duration::from_secs(3600);
        std::fs::File::options().write(true).open(&left).unwrap().set_modified(hour_ago).unwrap();
        let mut dismissed = Session::default();
        let (project, age) = dismissed.offer_recovery().unwrap();
        assert!(project.tempo == 93.0 && age >= Duration::from_secs(3600));
        dismissed.execute("transport.tempo", &json!({"bpm": 94})).unwrap();
        assert!(dismissed.autosave().unwrap());
        drop(dismissed);

        // The newer work is offered first. The answer is about what was offered, though another window
        // has written since, and the older work is there for the start after.
        let mut next = Session::default();
        assert_eq!(next.offer_recovery().unwrap().0.tempo, 94.0);
        let mut other = working(95.0);
        next.execute("file.recover", &json!({})).unwrap();
        assert_eq!(next.project.tempo, 94.0);
        next.clear_autosave();
        other.clear_autosave();
        let mut last = Session::default();
        assert_eq!(last.offer_recovery().unwrap().0.tempo, 93.0);
        last.execute("file.discardRecovery", &json!({})).unwrap();
        assert!(recovery().is_none());
    }
}
