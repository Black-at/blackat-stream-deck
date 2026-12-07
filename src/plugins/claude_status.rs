//! Plugin « Statut de Claude » : la touche (ou l'écran de droite) montre si Claude Code travaille,
//! t'attend (question, demande d'accord) ou a fini.
//!
//! Claude Code prévient lui-même, grâce à des « hooks » réglés dans `~/.claude/settings.json` :
//! à chaque étape il lance `soomfon-deck.exe --claude-status <état>` (en arrière-plan, sans
//! fenêtre), qui note l'état dans `%APPDATA%\soomfon-deck\claude-status.json` puis s'arrête.
//! Le démon relit ce petit fichier chaque seconde, seulement s'il a changé et s'il est affiché.
//! Plusieurs conversations à la fois : « t'attend » l'emporte, puis « travaille », puis « fini ».

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};

const FILE: &str = "claude-status.json";
/// Au-delà, une conversation qui « travaille » sans donner signe de vie est considérée en pause.
const WORKING_STALE: u64 = 20 * 60;
/// « Terminé » reste affiché ce temps-là.
const DONE_SHOWN: u64 = 15 * 60;
/// Entrées plus vieilles oubliées.
const FORGET: u64 = 3 * 3600;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Working,
    Waiting,
    Done,
}

impl State {
    pub fn parse(s: &str) -> Option<State> {
        match s {
            "working" => Some(State::Working),
            "waiting" => Some(State::Waiting),
            "done" => Some(State::Done),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct Entry {
    state: State,
    at: u64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct StatusFile {
    sessions: BTreeMap<String, Entry>,
}

/// Ce qu'affiche le plugin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum View {
    /// Aucune conversation active (ou hooks pas encore réglés).
    Idle,
    Working,
    /// Nombre de conversations qui t'attendent.
    Waiting(u32),
    Done,
}

fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn read(path: &Path) -> StatusFile {
    std::fs::read_to_string(path).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}

/// Appelé par les hooks : note l'état d'une conversation (`end` = la retire). `hook_input` est le
/// JSON que Claude Code envoie au hook (on n'y lit que `session_id`).
pub fn record(app_dir: &Path, state: &str, hook_input: &str) {
    let session = serde_json::from_str::<serde_json::Value>(hook_input)
        .ok()
        .and_then(|v| v.get("session_id")?.as_str().map(str::to_string))
        .unwrap_or_else(|| "?".into());
    let path = app_dir.join(FILE);
    let mut file = read(&path);
    let now = now_secs();
    file.sessions.retain(|_, e| now.saturating_sub(e.at) < FORGET);
    match State::parse(state) {
        Some(s) => {
            file.sessions.insert(session, Entry { state: s, at: now });
        }
        None if state == "end" => {
            file.sessions.remove(&session);
        }
        None => return,
    }
    // Écriture atomique : le démon ne lit jamais un fichier à moitié écrit.
    let _ = std::fs::create_dir_all(app_dir);
    let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
    if std::fs::write(&tmp, serde_json::to_string(&file).unwrap_or_default()).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
}

fn view_of(file: &StatusFile, now: u64) -> View {
    let age = |e: &Entry| now.saturating_sub(e.at);
    let waiting = file.sessions.values().filter(|e| e.state == State::Waiting && age(e) < FORGET).count() as u32;
    if waiting > 0 {
        return View::Waiting(waiting);
    }
    if file.sessions.values().any(|e| e.state == State::Working && age(e) < WORKING_STALE) {
        return View::Working;
    }
    if file.sessions.values().any(|e| e.state == State::Done && age(e) < DONE_SHOWN) {
        return View::Done;
    }
    View::Idle
}

/// Côté démon : relit le fichier quand il change.
pub struct Watcher {
    path: PathBuf,
    modified: Option<SystemTime>,
    file: StatusFile,
}

impl Watcher {
    pub fn new(app_dir: &Path) -> Self {
        let mut w = Self { path: app_dir.join(FILE), modified: None, file: StatusFile::default() };
        w.refresh();
        w
    }

    pub fn refresh(&mut self) {
        let modified = std::fs::metadata(&self.path).and_then(|m| m.modified()).ok();
        if modified != self.modified {
            self.modified = modified;
            self.file = read(&self.path);
        }
    }

    pub fn view(&self) -> View {
        view_of(&self.file, now_secs())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hooks_puis_lecture() {
        let dir = std::env::temp_dir().join(format!("statut-claude-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut w = Watcher::new(&dir);
        assert_eq!(w.view(), View::Idle);
        record(&dir, "working", r#"{"session_id":"a","hook_event_name":"UserPromptSubmit"}"#);
        w.refresh();
        assert_eq!(w.view(), View::Working);
        record(&dir, "waiting", r#"{"session_id":"b"}"#);
        // Même seconde : on force la relecture (la date du fichier peut ne pas avoir bougé).
        w.modified = None;
        w.refresh();
        assert_eq!(w.view(), View::Waiting(1));
        record(&dir, "end", r#"{"session_id":"b"}"#);
        record(&dir, "done", r#"{"session_id":"a"}"#);
        w.modified = None;
        w.refresh();
        assert_eq!(w.view(), View::Done);
        // État inconnu : ignoré.
        record(&dir, "n'importe quoi", "{}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn vieux_etats_oublies() {
        let mut f = StatusFile::default();
        f.sessions.insert("a".into(), Entry { state: State::Working, at: 1000 });
        assert_eq!(view_of(&f, 1000 + 60), View::Working);
        assert_eq!(view_of(&f, 1000 + WORKING_STALE + 1), View::Idle);
        f.sessions.insert("b".into(), Entry { state: State::Done, at: 5000 });
        assert_eq!(view_of(&f, 5000 + 60), View::Done);
    }
}
