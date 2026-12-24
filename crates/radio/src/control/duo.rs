//! Party mit zwei Decks (André 31.10.2026): links und rechts spielen echte, gleichzeitig
//! laufende Seiten im Mixer ([`Cmd::PartyLoad`] usw.), der Crossfader blendet stufenlos mit
//! konstanter Leistung. Die Playlist bleibt das Modell: „läuft“ ist die hörbarere Seite,
//! „nächster“ die vorgeladene.
//!
//! - **Auto-Übergang an:** kurz vor dem Ende der laufenden Seite (Crossfade-Länge) startet die
//!   andere mit dem nächsten Titel, der Fader fährt im Mixer hinüber. Eine Handbewegung
//!   ersetzt die Fahrt sofort, die Automatik fährt nicht dagegen.
//! - **Aus:** der DJ startet jede Seite selbst und blendet von Hand.
//! - In beiden Fällen lädt eine Seite, die steht und nicht hörbar ist, den nächsten Titel nach
//!   der hörbaren vor; eine zu Ende gelaufene Seite startet nie von selbst.
//!
//! Läuft beim Betreten die Playlist, übernimmt die linke Seite an derselben Stelle; beim
//! Verlassen übernimmt die Playlist die hörbare Seite an ihrer Stelle.
//!
//! Im Betrieb liest ein Hintergrund-Thread die Titel (derselbe Lader wie für die Playlist, die
//! hier ja nicht spielt). Bis die Datei da ist, steht der Titel schon auf der Seite, aber ohne
//! Puffer; was solange gedrückt wird, merkt sich [`Then`].

use std::path::Path;
use std::sync::atomic::Ordering;

use basedrop::Shared;

use super::Controller;
use crate::PARTY_SIDES;
use crate::audio::{Stereo, load_stereo, measure};
use crate::codes;
use crate::cues::CueFrames;
use crate::level::db_to_gain;
use crate::mixer::{Cmd, DECK_PLAYING, NONE};
use crate::preload::Poll;

/// Was eine Seite tut, sobald ihre Datei gelesen ist.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Then {
    /// Liegen bleiben (vorgeladen).
    #[default]
    Stand,
    /// Starten (Play gedrückt).
    Play,
    /// Die andere Seite ablösen (Auto-Übergang, „Weiter“).
    Blend,
    /// Zurück zum vorigen Titel: ablösen, oder im Stand nur hörbar werden.
    Back,
}

/// Eine Seite, deren Datei noch gelesen wird.
#[derive(Debug, Clone, Copy)]
struct SideLoad {
    /// Ab dieser Stelle statt ab Cue-In.
    from: Option<u64>,
    then: Then,
    /// Seit wann jemand darauf wartet (fürs Log).
    since: std::time::Instant,
}

/// Ergebnis von [`Controller::party_load`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Loaded {
    Ready,
    /// Der Hintergrund-Thread liest noch.
    Loading,
    /// Nicht lesbar, wird übersprungen.
    Failed,
}

/// Zustand der zwei Party-Seiten im Controller.
#[derive(Default)]
pub(super) struct Duo {
    /// Titel (uid) je Seite.
    uid: [Option<u32>; PARTY_SIDES],
    /// Puffer je Seite (für die Übergabe an die Playlist beim Verlassen).
    bufs: [Option<Shared<Stereo>>; PARTY_SIDES],
    /// Seiten, deren Titel feststeht, aber noch gelesen wird (dann fehlt ihr Puffer).
    loading: [Option<SideLoad>; PARTY_SIDES],
    /// Der Titel für einen Übergang ließ sich nicht lesen: der nächste soll ihn übernehmen.
    carry: bool,
    /// Seite blendet nach „Pause“ gerade aus und gilt im Mixer noch als spielend: Die Automatik
    /// darf in diesen Millisekunden keinen Übergang vormerken.
    stopping: [bool; PARTY_SIDES],
    /// Zuletzt gesehener „fertig“-Zähler je Seite.
    done_seen: [u32; PARTY_SIDES],
    /// Die Automatik hat für den laufenden Titel dieser Seite schon übergeben.
    fired: [bool; PARTY_SIDES],
    /// Der Titel auf der Seite ist gespielt (zu Ende oder abgelöst): Er darf nicht noch einmal
    /// der „nächste“ sein, sonst liefen zwei Titel im Kreis.
    played: [bool; PARTY_SIDES],
    /// Gesendete Starts je Seite und wann der letzte: Bis der Mixer ihn meldet
    /// ([`Status::party_plays`](crate::mixer::Status::party_plays)), gilt die Seite als spielend.
    plays: [u32; PARTY_SIDES],
    play_sent: [Option<std::time::Instant>; PARTY_SIDES],
    /// Diese Seite wird gerade abgelöst: Sie hält an, sobald der Fader drüben ist.
    handover: Option<usize>,
    /// „Weiter“ noch einmal gedrückt, während der Fader fuhr: gleich danach der nächste.
    again: bool,
    /// Eine Seite hat ihren Titel gewechselt: der Lader hält vielleicht einen, den niemand will.
    trim: bool,
    /// Die hörbare Seite (0 links, 1 rechts).
    live: usize,
}

/// Was die Oberfläche von einer Party-Seite zeigt.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PartySideView {
    /// Playlist-Index des Titels auf der Seite.
    pub index: Option<usize>,
    pub playing: bool,
    /// Der Titel wird noch gelesen.
    pub loading: bool,
    /// Er startet von selbst, sobald er gelesen ist.
    pub armed: bool,
    /// Stelle und Ende (Sekunden).
    pub position: f64,
    pub end: f64,
}

/// Schnappschuss der Party-Decks.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PartyDuoView {
    pub sides: [PartySideView; PARTY_SIDES],
    /// Die hörbare Seite.
    pub live: usize,
    /// Stellung des Crossfaders, wie der Mixer sie fährt (0 links, 1 rechts).
    pub fader: f32,
    /// Auto-Übergang an.
    pub auto: bool,
}

impl Controller {
    /// Party-Decks an: ab jetzt spielen die Seiten statt des Playlist-Abspielers. Läuft die
    /// Playlist (oder ist sie pausiert), übernimmt die linke Seite den Titel an seiner Stelle.
    pub fn party_enter(&mut self) {
        if self.duo.is_some() {
            return;
        }
        let mut duo = Duo::default();
        for s in 0..PARTY_SIDES {
            duo.done_seen[s] = self.status.party_done[s].load(Ordering::Acquire);
            duo.plays[s] = self.status.party_plays[s].load(Ordering::Acquire);
        }
        self.duo = Some(duo);
        // Wartet die Playlist noch auf eine Datei, darf der Titel nicht unter den Party-Decks
        // loslaufen; er kommt auf die linke Seite.
        let cur = self.status.current.load(Ordering::Acquire);
        if self.running && cur == NONE && (self.awaiting.is_some() || self.pending.is_some()) {
            self.stop();
        } else {
            self.wanted = None;
        }
        // Was gerade läuft bzw. pausiert ist, und an welcher Stelle.
        let cur = self.status.current.load(Ordering::Acquire);
        let take = if let Some((uid, pos, _)) = self.paused {
            Some((uid, pos, false))
        } else if self.running && cur != NONE {
            Some((cur, self.status.position.load(Ordering::Acquire), true))
        } else {
            None
        };
        self.send(Cmd::PartyFader { to: 0.0, frames: 0 });
        match take.and_then(|(uid, pos, play)| Some((self.index_of(uid)?, pos, play))) {
            Some((i, pos, play)) => {
                // Die Stelle nach dem Dekodieren nachmessen: so fehlt kaum etwas.
                let loaded = self.party_load(0, i, Some(pos));
                self.stop();
                if play && loaded == Loaded::Loading {
                    self.party_arm(0, Then::Play);
                } else if play && loaded == Loaded::Ready {
                    let now = self.status.position.load(Ordering::Acquire);
                    if now > pos {
                        self.send(Cmd::PartySeek(0, (now - pos) as i64));
                    }
                    self.party_play(0);
                }
            }
            None => {
                let i = self
                    .show
                    .first_music_from(self.cue_index())
                    .unwrap_or(usize::MAX);
                if i < self.show.playlist.len() {
                    self.party_load(0, i, None);
                }
            }
        }
        self.party_sync_idle();
        // Die Playlist spielt hier nicht: ihren zuletzt bereitgelegten Titel nicht mithalten.
        self.last_queued = None;
    }

    /// Party-Decks aus: spielt die hörbare Seite, übernimmt die Playlist sie an ihrer Stelle.
    pub fn party_leave(&mut self) {
        if self.dj.view {
            let _ = self.dj(super::dj::DjCommand::View { dj: false });
        }
        let Some(duo) = self.duo.take() else {
            return;
        };
        // Der Lader gehört wieder der Playlist.
        self.preload_key.clear();
        for s in 0..PARTY_SIDES {
            self.send(Cmd::PartyStop(s));
        }
        let l = duo.live;
        // Nichts zu hören, aber gleich käme ein Titel (er lädt noch, oder sein Start ist eben erst
        // hinaus): Die Playlist beginnt mit ihm, sonst würde es still.
        let sounds = |s: usize| self.status.party_state[s].load(Ordering::Acquire) == DECK_PLAYING;
        if !sounds(l) {
            let coming = (0..PARTY_SIDES).find(|&s| {
                duo.loading[s].is_some_and(|w| matches!(w.then, Then::Play | Then::Blend))
                    || self.party_start_pending(&duo, s)
            });
            if let Some(i) = coming
                .and_then(|s| duo.uid[s])
                .and_then(|u| self.index_of(u))
            {
                self.set_cue(i);
                self.start();
                return;
            }
        }
        self.preload.keep_only(&[]);
        let playing = self.status.party_state[l].load(Ordering::Acquire) == DECK_PLAYING;
        let pos = self.status.party_pos[l].load(Ordering::Acquire) as usize;
        let index = duo.uid[l].and_then(|u| self.index_of(u));
        let Some(i) = index else {
            return;
        };
        self.set_cue(i);
        if let (true, Some(buf)) = (playing, duo.bufs[l].clone()) {
            let e = &self.show.playlist[i];
            let (uid, gain) = (e.uid, db_to_gain(e.gain_db(self.show.target_lufs)));
            let mut cues = e.cues.frames(self.rate, buf.frames());
            cues.start = pos.clamp(cues.start, cues.end);
            self.paused = None;
            self.resume_at = None;
            self.send(Cmd::ClearNext);
            self.send(Cmd::Queue {
                uid,
                buf,
                gain,
                cues,
                lead: None,
                hold: false,
            });
            self.pending = Some(uid);
            self.pending_plays = self.status.plays.load(Ordering::Acquire);
            self.failed.clear();
            if let Some(buf) = duo.bufs[l].clone() {
                self.queued_bufs.push((uid, buf));
            }
            self.running = true;
            self.send(Cmd::Play);
        }
    }

    /// Sind die Party-Decks an?
    pub fn party_active(&self) -> bool {
        self.duo.is_some()
    }

    /// Auto-Übergang an oder aus (wird mit der Sendung gespeichert).
    pub fn set_party_auto(&mut self, on: bool) {
        self.show.party_auto = on;
    }

    pub fn party_auto(&self) -> bool {
        self.show.party_auto
    }

    /// Crossfader von Hand (0 links, 1 rechts). Ersetzt eine laufende Automatik-Fahrt.
    pub fn party_fader(&mut self, pos: f32) {
        if self.duo.is_some() && pos.is_finite() {
            // Die Hand ersetzt die Fahrt, dann laufen beide weiter, bis sie jemand anhält.
            if let Some(d) = self.duo.as_mut() {
                d.handover = None;
                d.again = false;
            }
            self.send(Cmd::PartyFader {
                to: pos.clamp(0.0, 1.0),
                frames: 0,
            });
        }
    }

    /// Seite `side` starten (▶ Play am Deck). Lädt ihr Titel noch, startet sie danach von selbst.
    pub fn party_play(&mut self, side: usize) {
        if self.duo.is_none() || side >= PARTY_SIDES {
            return;
        }
        if self.party_loaded(side) {
            if let Some(d) = self.duo.as_mut() {
                d.stopping[side] = false;
            }
            self.party_send_play(side);
        } else {
            self.party_arm(side, Then::Play);
        }
    }

    /// Seite `side` anhalten (die Stelle bleibt). Nimmt auch einen vorgemerkten Start zurück.
    pub fn party_pause(&mut self, side: usize) {
        if self.duo.is_some() && side < PARTY_SIDES {
            self.party_disarm(side);
            // Sollte die andere sie ablösen, sobald sie geladen ist: auch das ist vorbei.
            if self.party_then(1 - side) == Some(Then::Blend) {
                self.party_disarm(1 - side);
            }
            let playing = self.party_side_playing(side);
            if let Some(d) = self.duo.as_mut() {
                d.stopping[side] = playing;
            }
            self.send(Cmd::PartyStop(side));
        }
    }

    /// Spielt irgendeine Seite?
    pub fn party_playing(&self) -> bool {
        self.duo.is_some() && (0..PARTY_SIDES).any(|s| self.party_side_playing(s))
    }

    /// Alle Seiten halten an (die Stelle bleibt; Play macht dort weiter).
    pub fn party_pause_all(&mut self) {
        for s in 0..PARTY_SIDES {
            self.party_pause(s);
        }
    }

    /// Kommt gleich Ton, sobald ein Titel gelesen ist?
    pub fn party_armed(&self) -> bool {
        (0..PARTY_SIDES).any(|s| self.party_side_armed(s))
    }

    /// Play/Pause der großen Taste: läuft etwas, halten alle Seiten an; sonst startet die
    /// hörbare Seite (der Fader springt zu ihr). Wartet schon ein Start auf seine Datei, nimmt
    /// der Druck ihn zurück.
    pub fn party_toggle(&mut self) {
        if self.party_playing() || self.party_armed() {
            self.party_pause_all();
        } else {
            self.party_start();
        }
    }

    /// Startet die hörbare Seite, falls nichts läuft und nichts vorgemerkt ist.
    pub fn party_start(&mut self) {
        if self.duo.is_none() || self.party_playing() || self.party_armed() {
            return;
        }
        // Nach dem letzten Titel beginnt bei Zufall eine neue Runde.
        if self.shuffle && self.duo.as_ref().is_some_and(|d| d.uid.contains(&None)) {
            self.played.clear();
        }
        // „Zurück“ gedrückt, der vorige Titel lädt noch: Er soll spielen, nicht der alte.
        let l = (0..PARTY_SIDES)
            .find(|&s| self.party_then(s) == Some(Then::Back))
            .unwrap_or_else(|| self.party_live());
        // Der hörbare Titel zählt, auch wenn er noch lädt. Nur eine leere Seite überlässt der
        // anderen den Start.
        let side = if self.party_loaded(l) || self.party_loading(l) {
            l
        } else {
            1 - l
        };
        if self.party_loaded(side) || self.party_loading(side) {
            if let Some(d) = self.duo.as_mut() {
                d.live = side;
            }
            self.send(Cmd::PartyFader {
                to: side as f32,
                frames: 0,
            });
            self.party_play(side);
        }
    }

    /// „Weiter“: die andere Seite startet jetzt, der Fader fährt in der Crossfade-Länge hin.
    /// Läuft nichts, startet die hörbare Seite. Lädt die andere noch, folgt der Übergang danach.
    pub fn party_next(&mut self) {
        if self.duo.is_none() {
            return;
        }
        if self.dj.view {
            // DJ-Ansicht: dasselbe wie die Taste „Weiter · Übergang“ (#331).
            if let Err(e) = self.dj(super::dj::DjCommand::Transition) {
                self.say(crate::codes::MSG_PARTY_FAILED, e);
            }
            return;
        }
        if !self.party_playing() {
            self.party_start();
            return;
        }
        // Der Fader fährt noch: nicht zum alten Titel zurück, sondern danach weiter.
        if let Some(d) = self.duo.as_mut()
            && d.handover.is_some()
        {
            d.again = true;
            return;
        }
        let l = self.party_live();
        let o = 1 - l;
        if !self.party_loaded(o) {
            self.party_arm(o, Then::Blend);
            return;
        }
        let xf = self.crossfade_frames();
        self.party_transition(l, o, xf);
    }

    /// Vorheriger Titel: auf die andere Seite und hinüberblenden.
    pub fn party_previous(&mut self) {
        let Some(live_idx) = self.party_live_index() else {
            return;
        };
        let to = self.show.prev_music(live_idx).unwrap_or(live_idx);
        let o = 1 - self.party_live();
        match self.party_load(o, to, None) {
            Loaded::Ready => self.party_go_back(o),
            Loaded::Loading => self.party_arm(o, Then::Back),
            Loaded::Failed => {}
        }
    }

    /// Der vorige Titel liegt auf `o`: hinüberblenden, im Stand nur hörbar machen.
    fn party_go_back(&mut self, o: usize) {
        if self.party_playing() {
            let xf = self.crossfade_frames();
            self.party_transition(1 - o, o, xf);
        } else if let Some(d) = self.duo.as_mut() {
            d.live = o;
            self.send(Cmd::PartyFader {
                to: o as f32,
                frames: 0,
            });
        }
    }

    /// Die hörbare Seite beginnt von vorn.
    pub fn party_restart(&mut self) {
        let l = self.party_live();
        self.send(Cmd::PartySeek(l, i64::MIN / 2));
    }

    /// Auf der hörbaren Seite springen.
    pub fn party_seek(&mut self, seconds: f64) {
        if self.duo.is_none() || !seconds.is_finite() {
            return;
        }
        let l = self.party_live();
        let frames = (seconds * f64::from(self.rate)).round() as i64;
        self.send(Cmd::PartySeek(l, frames));
    }

    /// Playlist-Index des hörbaren Titels (auch wenn er steht).
    pub fn party_live_index(&self) -> Option<usize> {
        let d = self.duo.as_ref()?;
        d.uid[d.live].and_then(|u| self.index_of(u))
    }

    /// Schnappschuss für die Oberfläche (`None`, wenn die Party-Decks aus sind).
    pub fn party_view(&self) -> Option<PartyDuoView> {
        let d = self.duo.as_ref()?;
        let r = f64::from(self.rate);
        let sides = std::array::from_fn(|s| PartySideView {
            index: d.uid[s].and_then(|u| self.index_of(u)),
            playing: self.party_side_playing(s),
            loading: d.loading[s].is_some(),
            armed: self.party_side_armed(s),
            position: self.status.party_pos[s].load(Ordering::Acquire) as f64 / r,
            end: self.status.party_end[s].load(Ordering::Acquire) as f64 / r,
        });
        Some(PartyDuoView {
            sides,
            live: d.live,
            fader: f32::from_bits(self.status.party_fader.load(Ordering::Acquire)),
            auto: self.show.party_auto,
        })
    }

    /// Playlist-Index des Titels auf Seite `side`.
    pub(super) fn party_view_index(&self, side: usize) -> Option<usize> {
        let d = self.duo.as_ref()?;
        d.uid
            .get(side)
            .copied()
            .flatten()
            .and_then(|u| self.index_of(u))
    }

    pub(super) fn party_side_playing_pub(&self, s: usize) -> bool {
        self.party_side_playing(s)
    }

    pub(super) fn party_loaded_pub(&self, s: usize) -> bool {
        self.party_loaded(s)
    }

    /// „In A/B laden“ (DJ-Ansicht): Titel `index` auf Seite `side`.
    pub(super) fn party_load_side(&mut self, side: usize, index: usize) -> Loaded {
        self.party_load(side, index, None)
    }

    /// Wird der Titel auf Seite `s` noch gelesen?
    pub(super) fn party_loading(&self, s: usize) -> bool {
        self.duo.as_ref().is_some_and(|d| d.loading[s].is_some())
    }

    /// Übergang auf Seite `s`, sobald ihr Titel gelesen ist.
    pub(super) fn party_blend_when_ready(&mut self, s: usize) {
        self.party_arm(s, Then::Blend);
    }

    /// Der nächste Musiktitel nach dem auf Seite `side` (ohne die, die nicht laden ließen).
    pub(super) fn party_next_after(&mut self, side: usize) -> Option<usize> {
        let cur = self.party_view_index(side);
        let after = cur.map_or_else(|| self.cue_index(), |i| i + 1);
        let failed = self.failed.clone();
        self.candidates(cur, after, true)
            .into_iter()
            .find(|&i| !failed.contains(&self.show.playlist[i].uid))
    }

    /// Hörbare Seite (0 links, 1 rechts).
    pub(super) fn party_live_side(&self) -> usize {
        self.party_live()
    }

    // ---- intern ------------------------------------------------------------------------

    fn party_live(&self) -> usize {
        self.duo.as_ref().map_or(0, |d| d.live)
    }

    fn party_side_playing(&self, s: usize) -> bool {
        self.status.party_state[s].load(Ordering::Acquire) == DECK_PLAYING
            || self
                .duo
                .as_ref()
                .is_some_and(|d| self.party_start_pending(d, s))
    }

    /// Ist ein Start von Seite `s` hinaus, den der Mixer noch nicht gemeldet hat? Nach einer
    /// Sekunde (Warteschlange voll, Ausgabe steht) zählt wieder nur, was er meldet.
    fn party_start_pending(&self, d: &Duo, s: usize) -> bool {
        d.plays[s] != self.status.party_plays[s].load(Ordering::Acquire)
            && d.play_sent[s].is_some_and(|t| t.elapsed().as_secs() < 1)
    }

    fn party_send_play(&mut self, s: usize) {
        if let Some(d) = self.duo.as_mut() {
            // Vom gemeldeten Stand aus, falls früher ein Befehl verloren ging.
            if d.play_sent[s].is_none_or(|t| t.elapsed().as_secs() >= 1) {
                d.plays[s] = self.status.party_plays[s].load(Ordering::Acquire);
            }
            d.plays[s] = d.plays[s].wrapping_add(1);
            d.play_sent[s] = Some(std::time::Instant::now());
        }
        self.send(Cmd::PartyPlay(s));
    }

    fn party_loaded(&self, s: usize) -> bool {
        self.duo.as_ref().is_some_and(|d| d.bufs[s].is_some())
    }

    /// Was die ladende Seite `s` danach tut (`None`: sie lädt nicht).
    fn party_then(&self, s: usize) -> Option<Then> {
        Some(self.duo.as_ref()?.loading[s]?.then)
    }

    /// Startet Seite `s` von selbst, sobald ihr Titel gelesen ist? „Zurück“ im Stand tut das
    /// nicht.
    fn party_side_armed(&self, s: usize) -> bool {
        match self.party_then(s) {
            Some(Then::Play | Then::Blend) => true,
            Some(Then::Back) => self.party_playing(),
            Some(Then::Stand) | None => false,
        }
    }

    /// Wartet jemand auf den Titel dieser Seite?
    fn party_side_wanted(&self, s: usize) -> bool {
        self.party_then(s).is_some_and(|t| t != Then::Stand)
    }

    /// Merkt vor, was Seite `s` nach dem Laden tut, und zieht ihre Datei vor. Wirkt nur, solange
    /// sie lädt; dieselbe Vormerkung noch einmal ändert nichts.
    fn party_arm(&mut self, s: usize, then: Then) {
        let Some(w) = self.duo.as_mut().and_then(|d| d.loading[s].as_mut()) else {
            return;
        };
        if w.then == then {
            return;
        }
        if w.then == Then::Stand {
            w.since = std::time::Instant::now();
        }
        w.then = then;
        self.party_hurry(s);
    }

    /// Auf Seite `s` wartet jemand: ihre Datei überholt alles, was nur vorsorglich lädt.
    fn party_hurry(&mut self, s: usize) {
        if let Some(e) = self
            .party_view_index(s)
            .and_then(|i| self.show.playlist.get(i))
        {
            self.preload.hurry(&e.path);
        }
    }

    fn party_disarm(&mut self, s: usize) {
        if let Some(d) = self.duo.as_mut() {
            d.carry = false;
            d.again = false;
            if let Some(w) = d.loading[s].as_mut() {
                w.then = Then::Stand;
            }
        }
    }

    /// Übergang von Seite `from` auf `to`: `to` startet, der Fader fährt in `frames` hin.
    pub(super) fn party_transition(&mut self, from: usize, to: usize, frames: usize) {
        // Steht die alte Seite schon, liegt dort vielleicht der übernächste Titel: Er hat noch
        // nicht übergeben.
        let was_playing = self.party_side_playing(from);
        self.party_send_play(to);
        self.send(Cmd::PartyFader {
            to: to as f32,
            frames,
        });
        if let Some(d) = self.duo.as_mut() {
            d.fired[from] = was_playing;
            d.played[from] |= was_playing;
            d.fired[to] = false;
            d.stopping[to] = false;
            d.live = to;
            // Die DJ-Ansicht hält das alte Deck selbst an (`dj_handover_tick`).
            d.handover = (was_playing && !self.dj.view).then_some(from);
            d.again = false;
        }
        tracing::info!(from, to, frames, "party: transition");
    }

    /// Schon dekodierter Puffer für `path`: von einem Deck oder von der Playlist, die gerade noch
    /// gespielt hat (sonst läse der Wechsel in die Party den laufenden Titel noch einmal).
    fn party_buffer_of(&self, path: &Path) -> Option<Shared<Stereo>> {
        let d = self.duo.as_ref()?;
        let is = |uid: u32| {
            self.index_of(uid)
                .and_then(|i| self.show.playlist.get(i))
                .is_some_and(|e| e.path == path)
        };
        (0..PARTY_SIDES)
            .find_map(|s| d.bufs[s].clone().filter(|_| d.uid[s].is_some_and(is)))
            .or_else(|| {
                let (_, buf) = self.queued_bufs.iter().find(|(u, _)| is(*u))?;
                Some(buf.clone())
            })
    }

    /// Legt Playlist-Titel `index` auf Seite `side` (ab `from` Frames, sonst ab Cue-In). Im
    /// Betrieb liest ihn der Hintergrund-Thread, die Seite ist so lange leer: Dekodieren im
    /// Control-Thread hielte jede Taste auf (#570/#572, Moderator 22.12.2026).
    fn party_load(&mut self, side: usize, index: usize, from: Option<u64>) -> Loaded {
        let Some(e) = self.show.playlist.get(index) else {
            return Loaded::Failed;
        };
        let (uid, path) = (e.uid, e.path.clone());
        if let Some(d) = self.duo.as_mut() {
            d.trim = true;
            // Der Titel, der hier abgelöst wurde, ist weg.
            d.handover = d.handover.filter(|&s| s != side);
        }
        if let Some(buf) = self.party_buffer_of(&path) {
            self.dj_on_load(side);
            self.party_place(side, index, buf, from);
            return Loaded::Ready;
        }
        if self.background {
            if let Some(d) = self.duo.as_mut() {
                d.uid[side] = Some(uid);
                // Der alte Puffer geht vor dem Lesen: nie drei Titel zugleich im Speicher.
                d.bufs[side] = None;
                d.fired[side] = false;
                d.played[side] = false;
                d.loading[side] = Some(SideLoad {
                    from,
                    then: Then::Stand,
                    since: std::time::Instant::now(),
                });
            }
            self.send(Cmd::PartyEject(side));
            self.dj_on_load(side);
            // Oft schon fertig (die Playlist hatte ihn vorbereitet).
            return self.party_poll(side).unwrap_or(Loaded::Loading);
        }
        match load_stereo(&path, self.rate) {
            Ok(s) => {
                if let Some(e) = self.show.playlist.get_mut(index)
                    && !e.is_measured()
                {
                    e.set_measured(measure(&s, self.rate));
                }
                let buf = Shared::new(&self.collector.handle(), s);
                self.dj_on_load(side);
                self.party_place(side, index, buf, from);
                Loaded::Ready
            }
            Err(err) => {
                self.party_load_failed(uid, err);
                Loaded::Failed
            }
        }
    }

    /// Der Titel ist gelesen: ab in den Mixer.
    fn party_place(&mut self, side: usize, index: usize, buf: Shared<Stereo>, from: Option<u64>) {
        let e = &self.show.playlist[index];
        let uid = e.uid;
        let gain = db_to_gain(e.gain_db(self.show.target_lufs));
        let CueFrames { start, end, .. } = e.cues.frames(self.rate, buf.frames());
        let start = from.map_or(start, |p| (p as usize).clamp(start, end));
        self.send(Cmd::PartyLoad {
            side,
            buf: buf.clone(),
            gain,
            start,
            end,
        });
        if let Some(d) = self.duo.as_mut() {
            d.uid[side] = Some(uid);
            d.bufs[side] = Some(buf);
            d.fired[side] = false;
            d.played[side] = false;
            d.loading[side] = None;
        }
        self.dj_cue_at(side, start);
    }

    fn party_load_failed(&mut self, uid: u32, err: String) {
        tracing::warn!(art = "radio.party_load_failed", error = %err, "party: load failed");
        self.failed.push(uid);
        if self.shuffle {
            // Sonst würfelt der Zufall ihn wieder.
            self.played.push(uid);
        }
        self.say(codes::MSG_PARTY_LOAD_FAILED, err);
    }

    /// Sieht nach, ob die Datei der ladenden Seite `side` da ist, und legt sie ein. `None`: noch
    /// nicht. Nur ein kurzer Blick unter dem Schloss des Laders, für jeden Takt billig genug.
    fn party_poll(&mut self, side: usize) -> Option<Loaded> {
        let d = self.duo.as_ref()?;
        let from = d.loading[side].as_ref()?.from;
        let uid = d.uid[side]?;
        let Some(index) = self.index_of(uid) else {
            // Inzwischen aus der Playlist gelöscht.
            self.party_clear(side);
            return Some(Loaded::Failed);
        };
        let path = self.show.playlist[index].path.clone();
        if let Some(buf) = self.party_buffer_of(&path) {
            self.party_place(side, index, buf, from);
            return Some(Loaded::Ready);
        }
        match self.preload.poll(&path) {
            Poll::Pending => None,
            Poll::Ready => {
                // Zwischen den zwei Zeilen geändert: der nächste Takt fragt neu.
                let p = self.preload.take(&path)?;
                if let Some(e) = self.show.playlist.get_mut(index)
                    && !e.is_measured()
                {
                    e.set_measured(p.measured);
                }
                let buf = Shared::new(&self.collector.handle(), p.stereo);
                self.party_place(side, index, buf, from);
                Some(Loaded::Ready)
            }
            Poll::Failed => {
                let err = self
                    .preload
                    .take_failed(&path)
                    .unwrap_or_else(|| "Datei nicht lesbar".into());
                self.party_clear(side);
                self.party_load_failed(uid, err);
                Some(Loaded::Failed)
            }
        }
    }

    fn party_clear(&mut self, side: usize) {
        self.send(Cmd::PartyEject(side));
        if let Some(d) = self.duo.as_mut() {
            d.uid[side] = None;
            d.bufs[side] = None;
            d.loading[side] = None;
        }
    }

    /// Ladende Seiten: einlegen, was fertig ist, und ausführen, was solange gedrückt wurde.
    fn party_loading_tick(&mut self) {
        for side in 0..PARTY_SIDES {
            let Some(w) = self.duo.as_ref().and_then(|d| d.loading[side]) else {
                continue;
            };
            let Some(done) = self.party_poll(side) else {
                if w.then != Then::Stand {
                    self.party_hurry(side);
                }
                continue;
            };
            if done == Loaded::Failed {
                // Der Übergang gilt weiter, mit dem nächsten lesbaren Titel.
                if let Some(d) = self.duo.as_mut() {
                    d.carry |= matches!(w.then, Then::Play | Then::Blend) && !self.dj.view;
                }
                // Play galt dem Abend, nicht der kaputten Datei: dann eben die andere Seite.
                if w.then == Then::Play && !self.dj.view {
                    self.party_start();
                }
                continue;
            }
            if w.then != Then::Stand {
                self.log_wait(codes::DECK_WAIT_MS, w.since);
            }
            match w.then {
                Then::Stand => {}
                Then::Play => self.party_play(side),
                Then::Back => self.party_go_back(side),
                Then::Blend => self.party_blend_now(side),
            }
        }
    }

    /// Übergang auf die eben geladene Seite: so lang wie eingestellt, höchstens bis zum Ende der
    /// alten. Ist die schon zu Ende, gleich voll da.
    fn party_blend_now(&mut self, to: usize) {
        let from = 1 - to;
        let frames = if self.party_side_playing(from) {
            self.crossfade_frames().min(self.party_rest(from)).max(1)
        } else {
            1
        };
        self.party_transition(from, to, frames);
        if self.dj.view {
            self.dj_handover_from(from);
        }
    }

    /// Frames bis zum Ende der Seite.
    fn party_rest(&self, side: usize) -> usize {
        self.status.party_end[side]
            .load(Ordering::Acquire)
            .saturating_sub(self.status.party_pos[side].load(Ordering::Acquire)) as usize
    }

    /// Die Seite, die nicht hörbar ist und steht, bekommt den nächsten Titel nach der hörbaren.
    fn party_sync_idle(&mut self) {
        // DJ-Ansicht: der DJ lädt selbst („in A/B laden“).
        if self.dj.view {
            return;
        }
        let Some(d) = self.duo.as_ref() else {
            return;
        };
        let (l, uid_l, uid_o) = (d.live, d.uid[d.live], d.uid[1 - d.live]);
        let o = 1 - l;
        // Auf die Seite wartet schon jemand (z. B. „Zurück“): nicht austauschen.
        if self.party_side_playing(o) || self.party_side_wanted(o) {
            return;
        }
        let carry = self
            .duo
            .as_mut()
            .is_some_and(|d| std::mem::take(&mut d.carry));
        let cur = uid_l.and_then(|u| self.index_of(u));
        let keep = uid_o.and_then(|u| self.index_of(u));
        // Bei Zufall nicht jeden Takt neu würfeln: eine gültige Wahl bleibt liegen.
        let played = self.duo.as_ref().is_some_and(|d| d.played[o]);
        if self.shuffle && keep.is_some() && keep != cur && !played {
            return;
        }
        let want = self.party_next_after(l);
        if want == keep && keep.is_some() {
            // Derselbe ist wieder dran (Wiederholen mit zwei Titeln): Er darf noch einmal.
            if played {
                if let Some(d) = self.duo.as_mut() {
                    d.played[o] = false;
                    d.fired[o] = false;
                }
                if carry {
                    self.party_blend_now(o);
                }
            }
            return;
        }
        match want {
            Some(i) => match self.party_load(o, i, None) {
                Loaded::Ready if carry => self.party_blend_now(o),
                Loaded::Loading if carry => self.party_arm(o, Then::Blend),
                Loaded::Failed => {
                    if let Some(d) = self.duo.as_mut() {
                        d.carry = carry;
                    }
                }
                _ => {}
            },
            // Zufall traf eine unlesbare Datei: im nächsten Takt neu würfeln.
            None if carry && self.shuffle && !self.party_playing() => {
                if let Some(d) = self.duo.as_mut() {
                    d.carry = true;
                }
            }
            None if uid_o.is_some() => {
                // Nichts folgt (Ende der Playlist ohne Wiederholen, #434) oder der Titel ist
                // weg: die Seite leeren. Sonst bliebe der vorletzte, schon gespielte Titel
                // liegen, der Auto-Übergang startete ihn, und die letzten zwei liefen im Kreis.
                self.party_clear(o);
            }
            None => {}
        }
    }

    /// Takt der Party-Decks (aus [`Controller::pump`]).
    pub(super) fn party_tick(&mut self) {
        self.party_loading_tick();
        self.party_handover_tick();
        // Ein Start, den der Mixer noch nicht gemeldet hat, zählt als spielend. Sonst hielte
        // dieser Takt die neue Seite für frei und lüde ihr einen anderen Titel unter.
        let playing: [bool; PARTY_SIDES] = std::array::from_fn(|s| self.party_side_playing(s));
        let starting: [bool; PARTY_SIDES] = std::array::from_fn(|s| {
            self.duo
                .as_ref()
                .is_some_and(|d| self.party_start_pending(d, s))
        });
        let Some(d) = self.duo.as_mut() else {
            return;
        };
        let mut ended = [false; PARTY_SIDES];
        for (s, e) in ended.iter_mut().enumerate() {
            let done = self.status.party_done[s].load(Ordering::Acquire);
            *e = done != d.done_seen[s];
            d.done_seen[s] = done;
            d.played[s] |= *e;
        }
        // Hörbar: von den spielenden Seiten die, auf die der Fader zeigt.
        let x = f32::from_bits(self.status.party_fader.load(Ordering::Acquire));
        let live = match playing {
            [true, false] => 0,
            [false, true] => 1,
            [true, true] if x < 0.5 => 0,
            [true, true] if x > 0.5 => 1,
            _ => d.live,
        };
        d.live = live;
        for (stopping, playing) in d.stopping.iter_mut().zip(playing) {
            *stopping &= playing;
        }
        // In der DJ-Ansicht ist der Auto-Übergang aus (die Einstellung der Sendung bleibt).
        if self.show.party_auto && !self.dj.view {
            let o = 1 - live;
            let fired = d.fired[live] || d.stopping[live];
            let (here, played) = (d.bufs[o].is_some(), d.played[o]);
            let rest = self.party_rest(live);
            let xf = self.crossfade_frames();
            // Auch am Ende selbst: Kam der Takt erst danach dran, bliebe es sonst still.
            // Die Restzeit gilt erst, wenn der Mixer den Start gemeldet hat.
            let due = !starting[live] && (ended[live] || (xf > 0 && playing[live] && rest <= xf));
            if due && !fired && !playing[o] {
                if here && !played {
                    self.party_transition(live, o, rest.max(1));
                } else if here {
                    // Dort liegt noch der gespielte Titel: gleich unten kommt der nächste.
                    if let Some(d) = self.duo.as_mut() {
                        d.carry = true;
                    }
                } else {
                    // Der nächste Titel lädt noch: Er übernimmt, sobald er da ist, auch wenn
                    // dieser bis dahin zu Ende ist.
                    self.party_arm(o, Then::Blend);
                }
            }
        }
        // Eine hörbare Seite ist zu Ende und steht: die andere ist jetzt dran (sie startet nicht
        // von selbst), die fertige lädt danach den Titel hinter ihr vor.
        if let Some(d) = self.duo.as_mut() {
            let l = d.live;
            if ended[l] && !d.carry && !playing[l] && d.uid[1 - l].is_some() && !playing[1 - l] {
                d.live = 1 - l;
            }
        }
        self.party_mark_played();
        self.party_sync_idle();
        self.party_trim();
    }

    /// Die alte Seite `from` eines laufenden Übergangs hält hinterher an (Wechsel der Ansicht).
    pub(super) fn party_handover_from(&mut self, from: usize) {
        if let Some(d) = self.duo.as_mut() {
            d.handover = Some(from);
        }
    }

    /// Nach einem Übergang hält die alte Seite an, sobald der Fader drüben ist. Liefe sie
    /// unhörbar weiter, wäre am Ende des neuen Titels keine Seite für den nächsten frei.
    fn party_handover_tick(&mut self) {
        let Some(from) = self.duo.as_ref().and_then(|d| d.handover) else {
            return;
        };
        let to = 1 - from;
        // Der Fader meldet erst nach dem Start der neuen Seite, wo er wirklich steht.
        if self
            .duo
            .as_ref()
            .is_some_and(|d| self.party_start_pending(d, to))
        {
            return;
        }
        let x = f32::from_bits(self.status.party_fader.load(Ordering::Acquire));
        if (x - to as f32).abs() > 1e-3 {
            return;
        }
        let again = self.duo.as_ref().is_some_and(|d| d.again);
        if self.party_side_playing(from) {
            self.party_pause(from);
        }
        if let Some(d) = self.duo.as_mut() {
            d.handover = None;
            d.again = false;
            // „Weiter“ kam währenddessen noch einmal.
            d.carry |= again;
        }
    }

    /// Zufall: Was hörbar lief, kommt in dieser Runde nicht noch einmal.
    fn party_mark_played(&mut self) {
        if !self.shuffle {
            return;
        }
        let l = self.party_live();
        if self.party_side_playing(l)
            && let Some(uid) = self.duo.as_ref().and_then(|d| d.uid[l])
            && !self.played.contains(&uid)
        {
            self.played.push(uid);
        }
    }

    /// Der Lader behält nur, worauf eine Seite wartet: Ein langer Mix, der doch nicht gewünscht
    /// war, läge sonst den ganzen Abend im Speicher.
    fn party_trim(&mut self) {
        let Some(d) = self.duo.as_mut() else {
            return;
        };
        if !std::mem::take(&mut d.trim) {
            return;
        }
        let waiting: Vec<_> = (0..PARTY_SIDES)
            .filter(|&s| self.party_loading(s))
            .filter_map(|s| self.show.playlist.get(self.party_view_index(s)?))
            .map(|e| e.path.clone())
            .collect();
        self.preload.keep_only(&waiting);
    }
}
