//! The typing keyboard: which notes the computer keyboard's keys play, and when each ends.
//!
//! A platform can keep a key-up to itself, or send one while the key is still down. So the keys that
//! are down are recorded here, from every event of the window in its order, whatever has the focus.

use eframe::egui::{self, Event, ImeEvent, Key};

/// How long a key counts as down without a sign of it, once its key-up may not come: longer than the
/// slowest auto-repeat of Windows (0.5 s).
const SIGN_SECS: f64 = 0.6;

/// A note to start (`true`) or to end.
pub type Change = (u8, bool);

/// The piano keys that are down on the computer keyboard.
#[derive(Default)]
pub struct TypingKeys {
    held: Vec<Held>,
    /// The frame's events, until the pass or [`Self::without_a_pass`] takes them.
    input: Vec<Arrived>,
    /// What the frames without a pass since the last one made of their events, which come again until a pass gets them.
    followed: Vec<News>,
    /// Whether the window has the focus, and whether it lost it in this frame.
    focused: bool,
    left: bool,
    /// Whether Ctrl (Cmd on a Mac) is down: X, C and V then give no key events.
    command: bool,
}

struct Held {
    key: Key,
    physical: Option<Key>,
    /// The note that sounds. None for a key that something else took, and one whose note ended first.
    note: Option<u8>,
    end: End,
}

/// What tells that a key came up.
#[derive(Clone, Copy, PartialEq)]
enum End {
    /// Its key-up.
    KeyUp,
    /// No sign of the key until this time, as its key-up may not come.
    Silence(f64),
    /// It came up unseen, and its next press is a new one.
    Unseen,
}

impl Held {
    /// Whether this is the key an event names: by its place, or by its letter when either has no place.
    fn is(&self, key: Key, physical: Option<Key>) -> bool {
        self.physical.zip(physical).map_or(self.key == key, |(held, other)| held == other)
    }

    fn may_be_up(&self) -> bool {
        matches!(self.end, End::Silence(_))
    }

    fn is_silent_since(&self, now: f64) -> bool {
        matches!(self.end, End::Silence(until) if until <= now)
    }
}

/// An event to follow, in its place among the others.
struct Arrived {
    event: Event,
    news: News,
}

/// What is known of an event.
#[derive(Clone, Copy, PartialEq)]
enum News {
    New,
    /// A frame without a pass followed it.
    Followed,
    /// The same, and it was the auto-repeat of a key that was down.
    Repeat,
    /// The framework gives it later than the window got it. Its frame followed it already, unless the control channel
    /// sent it.
    Late,
}

/// Who gets the presses of a frame.
enum Presses {
    /// Not known: no pass runs. The next pass gets the same presses again.
    Unknown,
    /// Those that nothing else claimed. None while the typing keyboard is off.
    Unclaimed(Vec<Event>),
}

impl Presses {
    /// Takes the unclaimed press that is `event`.
    fn take(&mut self, event: &Event) -> Option<Event> {
        match self {
            Self::Unknown => None,
            Self::Unclaimed(presses) => presses.iter().position(|press| same_key_event(press, event)).map(|at| presses.remove(at)),
        }
    }
}

impl TypingKeys {
    /// Takes the events of a frame before the framework does: a focused text field keeps some of them.
    /// `waited` events of an earlier frame come first, then those that no pass got yet.
    pub fn read(&mut self, events: &[Event], waited: usize, focused: bool) {
        let known = std::iter::repeat_n(News::New, waited).chain(self.followed.iter().copied()).chain(std::iter::repeat(News::New));
        self.input = events.iter().zip(known).map(|(event, news)| Arrived { event: event.clone(), news }).collect();
        self.left = std::mem::replace(&mut self.focused, focused) && !focused;
    }

    /// Plays a pass. `unclaimed` holds the key events that nothing else took, `delivered` all that egui got.
    pub fn play(&mut self, on: bool, unclaimed: Vec<Event>, delivered: &[Event], now: f64) -> Vec<Change> {
        let mut changes = Vec::new();
        if !on {
            self.end_all(&mut changes);
        }
        self.followed.clear();
        let mut events = with_late_keys(std::mem::take(&mut self.input), delivered);
        self.follow(&mut events, Presses::Unclaimed(if on { unclaimed } else { Vec::new() }), now, &mut changes);
        changes
    }

    /// Ends the notes of a frame that runs no pass, as in a hidden window.
    pub fn without_a_pass(&mut self, on: bool, now: f64) -> Vec<Change> {
        let mut changes = Vec::new();
        if !on {
            self.end_all(&mut changes);
        }
        let mut events = std::mem::take(&mut self.input);
        self.follow(&mut events, Presses::Unknown, now, &mut changes);
        self.followed = events.iter().map(|arrived| arrived.news).collect();
        changes
    }

    /// When to look at the keys again if no event comes before.
    pub fn next_look(&self) -> Option<f64> {
        let waits = |held: &Held| match held.end {
            End::Silence(until) if held.note.is_some() || !self.command => Some(until),
            _ => None,
        };
        self.held.iter().filter_map(waits).reduce(f64::min)
    }

    fn follow(&mut self, events: &mut [Arrived], mut presses: Presses, now: f64, changes: &mut Vec<Change>) {
        let mut before = None;
        for arrived in events {
            if !matches!(presses, Presses::Unknown) || arrived.news == News::New {
                self.follow_one(arrived, before, &mut presses, now, changes);
            }
            before = Some(&arrived.event);
        }
        if std::mem::take(&mut self.left) {
            self.leave(changes);
        }
        self.end_silent_keys(now, changes);
    }

    fn follow_one(&mut self, arrived: &mut Arrived, before: Option<&Event>, presses: &mut Presses, now: f64, changes: &mut Vec<Change>) {
        let mut news = News::Followed;
        match &arrived.event {
            Event::Key { key, physical_key, pressed: true, .. } => news = self.press(arrived, (*key, *physical_key), presses, changes),
            Event::Key { key, physical_key, .. } if stands_for_a_repeat(before, &arrived.event) => self.expect_a_sign(now, |held| held.is(*key, *physical_key)),
            Event::Key { key, physical_key, .. } => self.let_go(|held| held.is(*key, *physical_key), changes),
            Event::Cut => self.expect_a_sign(now, |held| held.may_be_up() && held.key == Key::X),
            Event::Copy => self.expect_a_sign(now, |held| held.may_be_up() && held.key == Key::C),
            Event::Paste(_) | Event::PasteImage(_) => self.expect_a_sign(now, |held| held.may_be_up() && held.key == Key::V),
            // macOS doesn't tell the app of keys that come up while an input method composes text.
            Event::Ime(ImeEvent::Preedit { text, .. }) if !text.is_empty() => {
                self.end_all(changes);
                self.expect_a_sign(now, |_| true);
            }
            Event::ModifiersChanged(modifiers) => self.follow_command(modifiers.command, now),
            Event::WindowFocused(false) => self.leave(changes),
            _ => {}
        }
        arrived.news = news;
    }

    /// Plays a press, unless it is an auto-repeat or something else took it.
    fn press(&mut self, arrived: &Arrived, (key, physical): (Key, Option<Key>), presses: &mut Presses, changes: &mut Vec<Change>) -> News {
        let unclaimed = presses.take(&arrived.event);
        let Some(note) = typing_note(key, physical).map(|note| loopcraft_project::ROOT_KEY + note) else { return News::Followed };
        let known = self.held.iter_mut().find(|held| held.is(key, physical));
        let came_up_unseen = known.as_ref().is_some_and(|held| held.end == End::Unseen);
        // A press that comes late was silent in its own frame.
        let is_repeat = |held: &Held| !came_up_unseen && !(arrived.news == News::Late && held.note.is_none());
        if let Some(held) = known.filter(|held| is_repeat(held)) {
            // The key is down, and its key-up will come.
            held.end = End::KeyUp;
            return News::Repeat;
        }
        if matches!(presses, Presses::Unknown) || arrived.news == News::Repeat {
            return News::Followed;
        }
        self.held.retain(|held| !held.is(key, physical));
        // egui takes a press for a repeat when it never saw the key come up.
        let plays = matches!(unclaimed, Some(Event::Key { repeat, modifiers, .. }) if !modifiers.any() && (!repeat || came_up_unseen));
        self.held.push(Held { key, physical, note: plays.then_some(note), end: End::KeyUp });
        changes.extend(plays.then_some((note, true)));
        News::Followed
    }

    /// Counts the keys that `which` picks as down for now, though their key-up may not come.
    fn expect_a_sign(&mut self, now: f64, which: impl Fn(&Held) -> bool) {
        for held in self.held.iter_mut().filter(|held| which(held) && held.end != End::Unseen) {
            held.end = End::Silence(now + SIGN_SECS);
        }
    }

    /// A key that is still down when Ctrl comes up repeats as a key again.
    fn follow_command(&mut self, down: bool, now: f64) {
        if std::mem::replace(&mut self.command, down) && !down {
            self.expect_a_sign(now, |held| held.may_be_up() && held.note.is_none());
        }
    }

    fn end_silent_keys(&mut self, now: f64, changes: &mut Vec<Change>) {
        for held in self.held.iter_mut().filter(|held| held.is_silent_since(now)) {
            changes.extend(held.note.take().map(|note| (note, false)));
            if !self.command {
                held.end = End::Unseen;
            }
        }
    }

    /// Ends the notes of the keys that `which` picks, and forgets them. One that came up unseen stays known, for a
    /// press that a hidden window leaves to the next pass.
    fn let_go(&mut self, which: impl Fn(&Held) -> bool, changes: &mut Vec<Change>) {
        let gone = self.held.extract_if(.., |held| which(held) && held.end != End::Unseen);
        changes.extend(gone.filter_map(|held| held.note).map(|note| (note, false)));
    }

    /// Lets every key go: they come up in the other window.
    fn leave(&mut self, changes: &mut Vec<Change>) {
        self.let_go(|_| true, changes);
        self.command = false;
    }

    /// Ends every note. The keys stay down, so their auto-repeat starts none.
    fn end_all(&mut self, changes: &mut Vec<Change>) {
        changes.extend(self.held.iter_mut().filter_map(|held| held.note.take()).map(|note| (note, false)));
    }
}

/// Whether the key-up `event` stands for an auto-repeat that egui-winit made a Cut, Copy or Paste of.
/// The key is still down then, and no key-up comes when it does come up. A Paste can come later, or not at all.
fn stands_for_a_repeat(before: Option<&Event>, event: &Event) -> bool {
    match event {
        Event::Key { key, pressed: false, modifiers, .. } if modifiers.command => {
            matches!((before, key), (Some(Event::Cut), Key::X) | (Some(Event::Copy), Key::C) | (_, Key::V))
        }
        _ => false,
    }
}

/// Whether both are the same key event. Only egui knows which presses are repeats, so `read` can't.
fn same_key_event(one: &Event, other: &Event) -> bool {
    let parts = |event: &Event| match event {
        Event::Key { key, physical_key, pressed, modifiers, .. } => Some((*key, *physical_key, *pressed, *modifiers)),
        _ => None,
    };
    parts(one).is_some() && parts(one) == parts(other)
}

/// The events of a frame with the key events that only the framework gives, in their places: those it held back
/// from an earlier frame, the key-ups it asked macOS for, and the control channel's.
fn with_late_keys(read: Vec<Arrived>, delivered: &[Event]) -> Vec<Arrived> {
    let mut read = std::collections::VecDeque::from(read);
    let mut events = Vec::new();
    for event in delivered.iter().filter(|event| matches!(event, Event::Key { .. })) {
        match read.iter().position(|arrived| same_key_event(&arrived.event, event)) {
            Some(at) => events.extend(read.drain(..=at)),
            None => events.push(Arrived { event: event.clone(), news: News::Late }),
        }
    }
    events.extend(read);
    events
}

/// The semitone above C5 that a key of the typing keyboard plays: `key` is the name the layout
/// gives it, `physical` its place on a US keyboard (none for a key sent by name, from the control
/// channel or a test: its name is its place). `None` for a key that plays nothing, and for a
/// keypad digit that moves the cursor with Num Lock off (it has a digit's place).
pub fn typing_note(key: egui::Key, physical: Option<egui::Key>) -> Option<u8> {
    use egui::Key as K;
    let moves = [K::ArrowDown, K::ArrowLeft, K::ArrowRight, K::ArrowUp, K::Home, K::End, K::PageUp, K::PageDown, K::Insert, K::Delete];
    if moves.contains(&key) {
        return None;
    }
    let key = physical.unwrap_or(key);
    const KEYS: [(K, u8); 25] = [
        (K::Z, 0),
        (K::S, 1),
        (K::X, 2),
        (K::D, 3),
        (K::C, 4),
        (K::V, 5),
        (K::G, 6),
        (K::B, 7),
        (K::H, 8),
        (K::N, 9),
        (K::J, 10),
        (K::M, 11),
        (K::Q, 12),
        (K::Num2, 13),
        (K::W, 14),
        (K::Num3, 15),
        (K::E, 16),
        (K::R, 17),
        (K::Num5, 18),
        (K::T, 19),
        (K::Num6, 20),
        (K::Y, 21),
        (K::Num7, 22),
        (K::U, 23),
        (K::I, 24),
    ];
    KEYS.iter().find(|(k, _)| *k == key).map(|&(_, offset)| offset)
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::Modifiers;
    use std::collections::{HashMap, HashSet};

    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Act {
        Press(Key),
        Release(Key),
        /// The auto-repeat of the last key pressed.
        Repeat,
        Ctrl(bool),
        /// An input method starts, or ends, composing text.
        Compose(bool),
        /// The window loses the focus, and every key comes up before it gets it back.
        Focus(bool),
        /// A second goes by, and the key that repeats does so all the while.
        Wait,
    }

    /// What the platforms do differently.
    #[derive(Clone, Copy)]
    struct Platform {
        name: &'static str,
        /// Whether a key-up reaches the window while an input method composes text.
        key_up_while_composing: bool,
        /// Whether Ctrl+V gives its Paste. On Wayland it comes later, and an empty clipboard has none.
        paste: bool,
    }

    /// What comes after an act.
    #[derive(Clone, Copy, Debug)]
    enum Then {
        /// The next act, in the same frame.
        Next,
        /// The end of a frame that runs a pass.
        Pass,
        /// The end of a frame of a hidden window, which runs none.
        Hidden,
    }

    /// A person at a keyboard, the window layer that turns keys into egui's events, and the typing keyboard.
    struct Desk {
        platform: Platform,
        /// What comes after each act, over and over.
        frames: &'static [Then],
        acts: usize,
        typing: TypingKeys,
        now: f64,
        batch: Vec<Event>,
        /// The events that hidden frames had, kept for the next pass.
        kept: Vec<Event>,
        down: Vec<Key>,
        repeating: Option<Key>,
        ctrl: bool,
        composing: bool,
        focused: bool,
        /// The keys the window layer sent as down, and those it made a clipboard event of since.
        sent: HashSet<Key>,
        clipped: HashSet<Key>,
        /// The keys pressed with Ctrl or into the input method. The window may hear of one first by its repeat
        /// after that, which is the same as a new press, so it may play then.
        untold: HashSet<Key>,
        may_play: Vec<Key>,
        may_start: usize,
        /// Whether a note lasted longer than it may after its key.
        late: bool,
        egui_down: HashSet<Key>,
        /// The keys that came up without a key-up.
        unseen: HashSet<Key>,
        /// The notes that sound, and since when each does without its key.
        sounding: HashMap<u8, Option<f64>>,
        starts: usize,
        /// The notes that sound, and how many started, had the window seen every key.
        expected: Vec<Key>,
        expected_starts: usize,
    }

    fn note(key: Key) -> u8 {
        loopcraft_project::ROOT_KEY + typing_note(key, Some(key)).expect("a piano key")
    }

    fn modifiers(ctrl: bool) -> Modifiers {
        if ctrl { Modifiers::COMMAND | Modifiers::CTRL } else { Modifiers::NONE }
    }

    impl Desk {
        fn new(platform: Platform, frames: &'static [Then]) -> Self {
            Self {
                platform,
                frames,
                acts: 0,
                typing: TypingKeys::default(),
                now: 0.0,
                batch: Vec::new(),
                kept: Vec::new(),
                down: Vec::new(),
                repeating: None,
                ctrl: false,
                composing: false,
                focused: true,
                sent: HashSet::new(),
                clipped: HashSet::new(),
                untold: HashSet::new(),
                may_play: Vec::new(),
                may_start: 0,
                late: false,
                egui_down: HashSet::new(),
                unseen: HashSet::new(),
                sounding: HashMap::new(),
                starts: 0,
                expected: Vec::new(),
                expected_starts: 0,
            }
        }

        /// Whether a person can do `act` now.
        fn can(&self, act: Act) -> bool {
            match act {
                Act::Press(key) => self.focused && !self.down.contains(&key),
                Act::Release(key) => self.down.contains(&key),
                Act::Repeat => self.repeating.is_some(),
                Act::Ctrl(down) => self.focused && self.ctrl != down,
                Act::Compose(starts) => self.focused && self.composing != starts,
                Act::Focus(back) => self.focused != back,
                Act::Wait => true,
            }
        }

        fn act(&mut self, act: Act) {
            match act {
                Act::Press(key) => {
                    if self.unseen.remove(&key) {
                        self.wait(false);
                    }
                    self.down.push(key);
                    self.repeating = Some(key);
                    if !self.ctrl && !self.composing {
                        self.expected.push(key);
                        self.expected_starts += 1;
                    } else {
                        self.untold.insert(key);
                    }
                    self.send_press(key);
                }
                Act::Release(key) => {
                    self.down.retain(|down| *down != key);
                    self.repeating = self.repeating.filter(|repeating| *repeating != key);
                    self.expected.retain(|sounding| *sounding != key);
                    self.may_play.retain(|sounding| *sounding != key);
                    self.send_release(key);
                }
                Act::Repeat => self.repeating.into_iter().for_each(|key| self.send_press(key)),
                Act::Ctrl(down) => {
                    self.ctrl = down;
                    self.batch.push(Event::ModifiersChanged(modifiers(down)));
                }
                Act::Compose(starts) => {
                    self.composing = starts;
                    self.preedit(if starts { "ㅎ" } else { "" });
                    if starts {
                        self.expected.clear();
                        self.may_play.clear();
                    }
                }
                Act::Focus(back) => {
                    self.focused = back;
                    if !back {
                        (self.ctrl, self.composing, self.repeating) = (false, false, None);
                        for keys in [&mut self.sent, &mut self.clipped, &mut self.untold, &mut self.unseen] {
                            keys.clear();
                        }
                        self.down.clear();
                        self.expected.clear();
                        self.may_play.clear();
                    }
                    self.batch.push(Event::WindowFocused(back));
                }
                Act::Wait => return self.wait(false),
            }
            match self.frames[self.acts % self.frames.len()] {
                Then::Next => {}
                Then::Pass => self.frame(false),
                Then::Hidden => self.frame(true),
            }
            self.acts += 1;
        }

        fn preedit(&mut self, text: &str) {
            self.batch.push(Event::Ime(ImeEvent::Preedit { text: text.into(), active_range_chars: None }));
        }

        fn key(&mut self, key: Key, pressed: bool) {
            self.batch.push(Event::Key { key, physical_key: Some(key), pressed, repeat: false, modifiers: modifiers(self.ctrl) });
        }

        /// A key going down or repeating, as egui-winit gives it.
        fn send_press(&mut self, key: Key) {
            if self.composing {
                return self.preedit("ㅎ");
            }
            let clip = match key {
                Key::X => Some(Event::Cut),
                Key::C => Some(Event::Copy),
                Key::V => Some(Event::Paste(String::new())),
                _ => None,
            };
            let Some(clip) = clip.filter(|_| self.ctrl) else {
                self.clipped.remove(&key);
                if self.untold.remove(&key) && !self.ctrl {
                    self.may_play.push(key);
                    self.may_start += 1;
                }
                self.sent.insert(key);
                return self.key(key, true);
            };
            if self.platform.paste || key != Key::V {
                self.batch.push(clip);
            }
            if self.sent.remove(&key) {
                self.key(key, false);
            }
            self.clipped.insert(key);
        }

        fn send_release(&mut self, key: Key) {
            self.untold.remove(&key);
            if self.composing && !self.platform.key_up_while_composing {
                self.unseen.insert(key);
                return;
            }
            let clipped = self.clipped.remove(&key);
            if self.sent.remove(&key) {
                self.key(key, false);
                // It looks the same as the first repeat of Ctrl+V, whose Paste may not come.
                if self.ctrl && key == Key::V {
                    self.unseen.insert(key);
                }
            } else if clipped {
                self.unseen.insert(key);
            }
        }

        fn frame(&mut self, hidden: bool) {
            self.now += 1.0 / 60.0;
            self.kept.append(&mut self.batch);
            self.typing.read(&self.kept, 0, self.focused);
            let changes = if hidden {
                self.typing.without_a_pass(true, self.now)
            } else {
                let mut delivered = std::mem::take(&mut self.kept);
                for event in &mut delivered {
                    match event {
                        Event::Key { key, pressed: true, repeat, .. } => *repeat = !self.egui_down.insert(*key),
                        Event::Key { key, .. } => _ = self.egui_down.remove(key),
                        Event::WindowFocused(false) => self.egui_down.clear(),
                        _ => {}
                    }
                }
                let presses = delivered.iter().filter(|event| matches!(event, Event::Key { pressed: true, .. })).cloned().collect();
                self.typing.play(true, presses, &delivered, self.now)
            };
            for (note, on) in changes {
                let ends = self.sounding.remove(&note);
                assert_ne!(ends.is_some(), on, "a note starts and ends once");
                if on {
                    self.sounding.insert(note, None);
                    self.starts += 1;
                }
            }
            assert!(self.typing.next_look().is_none_or(|at| at > self.now), "a look at the keys that finds nothing");
            let in_time = self.now - SIGN_SECS - 0.1;
            for (on, since) in &mut self.sounding {
                let has_its_key = self.expected.iter().chain(&self.may_play).any(|key| note(*key) == *on);
                *since = if has_its_key { None } else { since.or(Some(self.now)) };
                self.late |= since.is_some_and(|since| since < in_time);
            }
        }

        /// Lets a second go by. A note can end then with its key down, if its key-up won't come and it doesn't repeat.
        fn wait(&mut self, hidden: bool) {
            self.frame(hidden);
            for _ in 0..10 {
                self.now += 0.08;
                self.repeating.into_iter().for_each(|key| self.send_press(key));
                self.frame(hidden);
            }
            let shows = |key: &Key| !self.clipped.contains(key) || self.repeating == Some(*key) && (self.platform.paste || *key != Key::V);
            let (sure, unsure): (Vec<Key>, Vec<Key>) = self.expected.iter().partition(|key| shows(key));
            self.expected = sure;
            self.may_play.extend(unsure);
        }

        /// Checks what sounds in the end, and what did before.
        fn check(mut self, acts: &[Act]) {
            if matches!(self.frames[self.acts.wrapping_sub(1) % self.frames.len()], Then::Hidden) {
                self.wait(true);
            }
            self.wait(false);
            let case = format!("{acts:?}, {}, {:?}", self.platform.name, self.frames);
            let missing: Vec<_> = self.expected.iter().filter(|key| !self.sounding.contains_key(&note(**key))).collect();
            assert!(missing.is_empty(), "{case}: {missing:?} ended too soon");
            assert!(!self.late, "{case}: a note stays on");
            let starts = self.expected_starts..=self.expected_starts + self.may_start;
            assert!(starts.contains(&self.starts), "{case}: {} notes started, not {starts:?}", self.starts);
        }
    }

    /// Runs `check` with every order of up to `left` more acts.
    fn every_order(acts: &mut Vec<Act>, all: &[Act], left: usize, check: &mut impl FnMut(&[Act]) -> bool) {
        for act in all {
            acts.push(*act);
            if check(acts) && left > 1 {
                every_order(acts, all, left - 1, check);
            }
            acts.pop();
        }
    }

    const LINUX: Platform = Platform { name: "Linux", key_up_while_composing: true, paste: true };
    const WAYLAND: Platform = Platform { name: "Linux without a Paste", key_up_while_composing: true, paste: false };
    const MACOS: Platform = Platform { name: "macOS", key_up_while_composing: false, paste: true };

    #[test]
    fn a_note_starts_and_ends_once_with_its_key_in_every_order_of_events() {
        use Then::{Hidden, Next, Pass};
        let frames: [&[Then]; 6] = [&[Pass], &[Next], &[Hidden], &[Next, Pass], &[Pass, Hidden, Hidden, Hidden], &[Hidden, Next, Pass]];
        let mut runs = 0;
        for platform in [LINUX, WAYLAND, MACOS] {
            for frames in frames {
                for clip in [Key::X, Key::V] {
                    use Act::{Compose, Ctrl, Focus, Press, Release, Repeat, Wait};
                    let all = [Press(Key::Z), Release(Key::Z), Press(clip), Release(clip), Repeat, Ctrl(true), Ctrl(false), Compose(true), Compose(false)];
                    let all: Vec<_> = all.into_iter().chain([Focus(false), Focus(true), Wait]).collect();
                    every_order(&mut Vec::new(), &all, 5, &mut |acts| {
                        let mut desk = Desk::new(platform, frames);
                        for act in acts {
                            if !desk.can(*act) {
                                return false;
                            }
                            desk.act(*act);
                        }
                        desk.check(acts);
                        runs += 1;
                        true
                    });
                }
            }
        }
        assert!(runs > 100_000, "{runs} orders");
    }

    #[test]
    fn a_note_starts_and_ends_once_with_its_key_in_long_orders_of_events() {
        use Act::{Compose, Ctrl, Focus, Press, Release, Repeat, Wait};
        let (z, v) = (Key::Z, Key::V);
        let orders: [(Platform, &[Then], &[Act]); 4] = [
            // The window gets a key again that it took for one still down.
            (LINUX, &[Then::Hidden], &[Press(v), Ctrl(true), Release(v), Ctrl(false), Press(v), Ctrl(true), Release(v)]),
            (MACOS, &[Then::Hidden], &[Press(z), Compose(true), Release(z), Compose(false), Press(z), Focus(false)]),
            // Ctrl comes up in another window.
            (MACOS, &[Then::Pass], &[Ctrl(true), Focus(false), Focus(true), Press(z), Compose(true), Release(z), Compose(false), Wait, Press(z)]),
            (WAYLAND, &[Then::Pass], &[Press(v), Ctrl(true), Repeat, Wait, Wait, Ctrl(false), Repeat, Release(v), Press(v)]),
        ];
        for (platform, frames, acts) in orders {
            let mut desk = Desk::new(platform, frames);
            for act in acts {
                assert!(desk.can(*act), "{act:?} in {acts:?}");
                desk.act(*act);
            }
            desk.check(acts);
        }
    }

    #[test]
    fn a_note_whose_key_came_up_unseen_does_not_wait_for_ctrl() {
        let acts = [Act::Press(Key::X), Act::Ctrl(true), Act::Repeat, Act::Release(Key::X), Act::Ctrl(false)];
        let mut desk = Desk::new(LINUX, &[Then::Pass]);
        for act in acts {
            desk.now += 0.25;
            desk.act(act);
        }
        desk.check(&acts);
    }
}
