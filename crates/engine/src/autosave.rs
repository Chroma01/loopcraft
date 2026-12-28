//! Crash recovery. While a project has unsaved changes, the session keeps a copy in the user's
//! data folder; a clean save, a clean exit or a new project removes it. If the copy is still there
//! at start-up, the last session crashed or was closed without asking, and its work can be
//! recovered. Each session writes copies of its own, also of work it recovered, and removes another's
//! only once the work in it was recovered or discarded. So work that was offered and not answered
//! stays, and two windows that recover the same work each keep what they make of it. No session
//! writes over a file that is there ([`in_new_file`]): newer work goes into a new one before the last is
//! removed. And it removes a file only if that holds, byte for byte, the work it is done with
//! ([`RecoveryCopy::remove`]), so whatever another wrote under the same name stays. Each changed copy
//! of a project that has a file is also kept among its backups (see [`crate::workspace`]).

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use loopcraft_project::{Project, VERSION};
use serde_json::{Value, json};

use crate::commands::{Command, cmd, no_history};
use crate::scope::{self, Scoped};
use crate::{Error, Result, Session};

pub const COMMANDS: &[Command] = &[
    no_history(cmd("file.recover", "Recover unsaved work", "", "", "", |s, _| {
        let (copy, mut project) = s.recovery_copy().ok_or_else(|| Error::NotFound("nothing to recover".into()))?;
        // The copy being recovered stays on disk until the work has a new one, even when this session wrote it.
        (s.autosaved, s.copy) = (None, None);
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
            s.copy.take_if(|own| own.path == copy.path);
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

/// Names in `dir` for recovery copies: by chance, so that sessions seldom want the same one.
fn names(dir: &Path) -> impl Iterator<Item = PathBuf> {
    std::iter::repeat_with(|| dir.join(format!("autosave-{}.loopproj", RandomState::new().build_hasher().finish() as u32)))
}

/// Has `create` make a file under the first of `names` that no file has. `create` must fail when
/// there is one, so that none is ever written over.
fn in_new_file(mut names: impl Iterator<Item = PathBuf>, create: impl Fn(&Path) -> std::io::Result<()>) -> std::io::Result<(PathBuf, std::io::Result<()>)> {
    let created = names.find_map(|path| match create(&path) {
        Err(e) if e.kind() == ErrorKind::AlreadyExists => None,
        created => Some((path, created)),
    });
    created.ok_or_else(|| ErrorKind::AlreadyExists.into())
}

/// Whether a file of this name is a recovery copy: one of [`names`], or `autosave.loopproj` of an earlier LoopCraft.
fn is_copy(file: &str) -> bool {
    let number = file.strip_prefix("autosave").and_then(|rest| rest.strip_suffix(".loopproj"));
    number.is_some_and(|n| n.is_empty() || n.strip_prefix('-').is_some_and(|n| n.parse::<u32>().is_ok()))
}

/// A recovery copy as a session wrote or read it.
#[derive(Clone)]
pub(crate) struct RecoveryCopy {
    path: PathBuf,
    bytes: Arc<Vec<u8>>,
    /// It goes once its work is recovered: the project a session makes of it has all that is in it.
    /// One of a later build may hold more, and then stays for that build.
    whole: bool,
}

impl RecoveryCopy {
    /// Whether the file has this work and no other, if it can be read.
    fn is_as_it_was(&self) -> std::io::Result<bool> {
        match std::fs::metadata(&self.path) {
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
            Ok(file) if file.is_file() && file.len() != self.bytes.len() as u64 => Ok(false),
            _ => Ok(std::fs::read(&self.path)? == *self.bytes),
        }
    }

    /// Removes the file if it still has this work.
    fn remove(&mut self) -> std::io::Result<()> {
        if self.is_as_it_was()? { self.remove_aside() } else { Ok(()) }
    }

    /// Removes the file under a name that no other session knows. Under its own, another could write
    /// it between a look at it and its removal. Newer work that came before the move stays there.
    fn remove_aside(&mut self) -> std::io::Result<()> {
        let dir = self.path.parent().unwrap_or(Path::new(""));
        let (aside, claimed) = in_new_file(names(dir), |path| std::fs::File::create_new(path).map(drop))?;
        claimed?;
        if let Err(e) = std::fs::rename(&self.path, &aside) {
            let _ = std::fs::remove_file(aside);
            return Err(e);
        }
        self.path = aside;
        if self.is_as_it_was()? { std::fs::remove_file(&self.path) } else { Ok(()) }
    }
}

/// Reads a recovery copy. One that a newer LoopCraft wrote in a newer format, or with an instrument or
/// effect that this one does not know, is not offered: it may be the only copy, and stays for that one.
fn read(path: PathBuf) -> Option<(RecoveryCopy, Project)> {
    let bytes = crate::read_file(&path).ok()?;
    parse(path, bytes.into())
}

fn parse(path: PathBuf, bytes: Arc<Vec<u8>>) -> Option<(RecoveryCopy, Project)> {
    let project: Project = serde_json::from_slice(&bytes).ok()?;
    // All that an older format has is known.
    let whole = project.version < VERSION || keeps_all(&bytes, &project);
    (project.version <= VERSION).then_some((RecoveryCopy { path, bytes, whole }, project))
}

/// Whether a session that opens `project`, read from `bytes`, has every value that is in them.
fn keeps_all(bytes: &[u8], project: &Project) -> bool {
    fn within(file: &Value, held: &Value) -> bool {
        match (file, held) {
            (Value::Object(file), Value::Object(held)) => file.iter().all(|(key, value)| held.get(key).is_some_and(|held| within(value, held))),
            (Value::Array(file), Value::Array(held)) => file.len() == held.len() && file.iter().zip(held).all(|(file, held)| within(file, held)),
            _ => file == held,
        }
    }
    let mut held = project.clone();
    held.sanitise();
    // Both from text: a number in it has fewer digits than the same one in memory.
    let held = serde_json::to_vec(&held).and_then(|held| serde_json::from_slice(&held));
    matches!((serde_json::from_slice(bytes), held), (Ok(file), Ok(held)) if within(&file, &held))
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

    /// The copy a recovery command is about, and the project in it: the one offered, then this
    /// session's own, then the newest.
    fn recovery_copy(&mut self) -> Option<(RecoveryCopy, Project)> {
        self.offered.take().or_else(|| match self.copy.clone() {
            Some(copy) => parse(copy.path, copy.bytes),
            None => newest(),
        })
    }

    /// Removes this session's recovery copy, if it wrote one (after a save, on a clean
    /// exit). A copy that was offered and not answered stays for the next start.
    pub fn clear_autosave(&mut self) {
        self.autosaved = None;
        self.stale_copies.extend(self.copy.take());
        self.remove_stale_copies();
    }

    fn remove_copy(&mut self, copy: RecoveryCopy) {
        self.stale_copies.push(copy);
        self.remove_stale_copies();
    }

    /// Removes the copies this session is done with. One that another program (a virus scanner) holds
    /// on to is tried again at each interval and at the exit; if it still can't go, the next start offers it.
    fn remove_stale_copies(&mut self) {
        self.stale_copies.retain_mut(|copy| copy.remove().is_err());
    }

    /// Writes the recovery copy if the project has unsaved changes it doesn't hold yet. Hosts
    /// call this every few seconds; it returns whether it wrote.
    pub fn autosave(&mut self) -> Result<bool> {
        self.remove_stale_copies();
        let held = self.autosaved == Some(self.revision) && self.copy.as_ref().is_some_and(|copy| copy.is_as_it_was().unwrap_or(true));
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
        let json = Arc::new(serde_json::to_vec(&*self.project).map_err(|e| Error::Io(e.to_string()))?);
        let (path, written) = in_new_file(names(&dir), |path| craft_atomic::write_new(path, &json)).map_err(io)?;
        let copy = RecoveryCopy { path, bytes: json.clone(), whole: true };
        // The last copy goes only now that the work has another. (The file can be there though the
        // write failed: its folder could not be flushed.)
        if (written.is_ok() || copy.is_as_it_was().is_ok_and(|same| same))
            && let Some(last) = self.copy.replace(copy)
        {
            self.remove_copy(last);
        }
        written.map_err(io)?;
        self.autosaved = Some(self.revision);
        // A named project also keeps each changed copy among its backups, stamped with the time it
        // is written there. From the bytes in hand: another session may have removed the file.
        if let Some(project) = &self.path
            && let Err(e) = crate::workspace::keep_backup(project, None, |part| std::fs::write(part, &*json))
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

    /// The work in the file at `path`, as its tempo.
    fn tempo_at(path: &Path) -> f64 {
        serde_json::from_slice::<Value>(&std::fs::read(path).unwrap()).unwrap()["tempo"].as_f64().unwrap()
    }

    #[test]
    fn a_new_copy_never_takes_the_place_of_a_file_that_is_there() {
        let mut s = working(91.0);
        let (there, free) = (s.copy.as_ref().unwrap().path.clone(), data_dir().unwrap().join("autosave-1.loopproj"));
        let work = serde_json::to_vec(&Project { tempo: 92.0, ..Project::default() }).unwrap();
        let write = || in_new_file([there.clone(), free.clone()].into_iter(), |path| craft_atomic::write_new(path, &work));
        let (path, written) = write().unwrap();
        written.unwrap();
        assert_eq!(path, free);
        assert_eq!(write().unwrap_err().kind(), ErrorKind::AlreadyExists);
        assert_eq!((tempo_at(&there), tempo_at(&free)), (91.0, 92.0));
        std::fs::remove_file(free).unwrap();
        s.clear_autosave();
    }

    /// Newer work under the name of a copy: from an earlier LoopCraft that still runs, which always
    /// writes to the same file, or when chance gives a name twice.
    #[test]
    fn whatever_removes_a_copy_leaves_newer_work_under_the_same_name() {
        type Removal = fn(&mut Session);
        let discard: Removal = |s| _ = s.execute("file.discardRecovery", &json!({})).unwrap();
        let recover: Removal = |s| _ = s.execute("file.recover", &json!({})).unwrap();
        let removals: [(&str, bool, Removal); 5] = [
            ("Discard of what was offered", false, discard),
            ("Recover of what was offered", false, recover),
            ("Discard of its own", true, discard),
            ("a save", true, Session::clear_autosave),
            ("a newer copy", true, |s| work_on(s, 94.0)),
        ];
        for (what, own, removal) in removals {
            let mut open = working(91.0);
            let path = open.copy.as_ref().unwrap().path.clone();
            let mut other = Session::default();
            let s = if own { &mut open } else { &mut other };
            if !own {
                s.offer_recovery().unwrap();
            }
            std::fs::write(&path, serde_json::to_vec(&Project { tempo: 93.0, ..Project::default() }).unwrap()).unwrap();
            removal(s);
            assert_eq!(tempo_at(&path), 93.0, "{what}");
            s.clear_autosave();
            assert_eq!(copies(), 1, "{what}");
            std::fs::remove_file(path).unwrap();
        }
    }

    #[test]
    fn work_written_between_the_look_at_a_copy_and_its_removal_stays() {
        let mut offered = Session::default();
        let mut open = working(91.0);
        offered.offer_recovery().unwrap();
        let (mut copy, _) = offered.offered.take().unwrap();
        assert!(copy.is_as_it_was().unwrap());
        std::fs::write(&copy.path, serde_json::to_vec(&Project { tempo: 93.0, ..Project::default() }).unwrap()).unwrap();
        copy.remove_aside().unwrap();
        assert!(copies() == 1 && recovery().unwrap().tempo == 93.0);
        std::fs::remove_file(copy.path).unwrap();
        open.clear_autosave();
    }

    #[test]
    fn a_copy_replaced_by_another_sessions_is_written_again() {
        let mut s = working(91.0);
        let path = s.copy.as_ref().unwrap().path.clone();
        std::fs::write(&path, serde_json::to_vec(&Project { tempo: 93.0, ..Project::default() }).unwrap()).unwrap();
        assert!(s.autosave().unwrap() && !s.autosave().unwrap());
        assert_eq!((tempo_kept(&s), tempo_at(&path)), (Some(91.0), 93.0));
        s.clear_autosave();
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn a_copy_that_could_not_be_removed_goes_when_it_can_be() {
        type Step = fn(&mut Session);
        let removals: [(&str, Step); 2] = [("a newer copy", |s| work_on(s, 92.0)), ("a save", Session::clear_autosave)];
        let retries: [(&str, Step); 2] = [("the next interval", |s| _ = s.autosave().unwrap()), ("the exit", Session::clear_autosave)];
        for (removal, remove) in removals {
            for (retry, again) in retries {
                for newer in [false, true] {
                    let mut s = working(91.0);
                    // A folder in its place: no file to remove.
                    let held = s.copy.clone().unwrap();
                    std::fs::remove_file(&held.path).unwrap();
                    std::fs::create_dir(&held.path).unwrap();
                    remove(&mut s);
                    std::fs::remove_dir(&held.path).unwrap();
                    let there = if newer { serde_json::to_vec(&Project::default()).unwrap() } else { held.bytes.to_vec() };
                    std::fs::write(&held.path, there).unwrap();
                    again(&mut s);
                    assert_eq!(held.path.exists(), newer, "{removal}, then {retry}: only the work that was to go");
                    s.clear_autosave();
                    assert_eq!(copies(), usize::from(newer), "{removal}, then {retry}");
                    let _ = std::fs::remove_file(held.path);
                }
            }
        }
    }

    /// A copy of this version goes once its work is recovered only if nothing in it is lost. A build
    /// that is later than this one, of the same version, can write what this one leaves out.
    #[test]
    fn a_copy_stays_when_recovering_it_loses_anything() {
        // From text, like any copy: there a number has fewer digits than in memory.
        let project = serde_json::to_string(&Project { tempo: 95.0, ..Project::default() }).unwrap();
        let param = |params: &mut Value| params.as_array_mut().unwrap().extend(vec![json!(0.5); 200]);
        type Change<'a> = (&'a str, &'a dyn Fn(&mut Value));
        let changes: [Change; 5] = [
            ("nothing", &|_| {}),
            ("a field", &|file| file["channels"][0]["future"] = json!({"depth": 1})),
            ("an empty field", &|file| file["channels"][0]["future"] = Value::Null),
            ("more parameters", &|file| param(&mut file["channels"][0]["plugin"]["params"])),
            ("a value past its range", &|file| file["swing"] = json!(2.0)),
        ];
        let path = data_dir().unwrap().join("autosave.loopproj");
        std::fs::create_dir_all(data_dir().unwrap()).unwrap();
        for version in [VERSION, VERSION + 1] {
            for (what, change) in changes {
                let mut file: Value = serde_json::from_str(&project).unwrap();
                change(&mut file);
                file["version"] = json!(version);
                let bytes = serde_json::to_vec(&file).unwrap();
                std::fs::write(&path, &bytes).unwrap();
                let mut s = Session::default();
                assert_eq!(s.offer_recovery().is_some(), version == VERSION, "{what}, version {version}");
                assert_eq!(s.execute("file.recover", &json!({})).is_ok(), version == VERSION);
                s.clear_autosave();
                let goes = version == VERSION && what == "nothing";
                assert!(std::fs::read(&path).ok() == (!goes).then_some(bytes), "{what}, version {version}");
                let _ = std::fs::remove_file(&path);
            }
        }
        assert_eq!(copies(), 0);
    }

    /// What this LoopCraft writes itself is all kept, so that no recovered work is offered again.
    #[test]
    fn a_recovered_song_leaves_no_copy_behind() {
        let songs = crate::COMMANDS.iter().filter(|c| c.id.starts_with("file.openDemo") || c.id.starts_with("file.newFromTemplate."));
        for song in songs {
            let mut crashed = Session::default();
            crashed.execute(song.id, &json!({})).unwrap();
            work_on(&mut crashed, 99.0);
            let mut s = Session::default();
            s.offer_recovery().unwrap();
            s.execute("file.recover", &json!({})).unwrap();
            assert_eq!(copies(), 1, "{}", song.id);
            s.clear_autosave();
        }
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
                assert!(others.iter().all(|s| s.copy.as_ref().is_some_and(|copy| copy.is_as_it_was().unwrap())), "{command}, {order}");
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
        assert!(copies() == 1 && !left.path.exists(), "the work moved to the first window's copy");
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
