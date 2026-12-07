//! Plugin « Tokens Claude » : combien de tokens Claude Code a utilisés aujourd'hui (ou dans la
//! conversation en cours), lu dans les fichiers que Claude Code garde sur ce PC
//! (`%USERPROFILE%\.claude\projects\…\*.jsonl`). Aucun compte, aucune clé, rien sur Internet.
//!
//! Léger : un petit fil relit les fichiers toutes les 30 s, seulement quand une touche ou l'écran
//! de droite affiche le compteur. Seuls les fichiers modifiés aujourd'hui (et la conversation la
//! plus récente) sont lus, puis seulement les lignes ajoutées depuis la lecture précédente.

use std::{
    collections::{HashMap, HashSet},
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

/// Intervalle entre deux lectures.
const PERIOD: Duration = Duration::from_secs(30);

/// Tokens comptés (comme les rapporte l'API : `usage` de chaque réponse).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Totals {
    pub input: u64,
    pub output: u64,
    pub cache_write: u64,
    pub cache_read: u64,
    /// Réponses de Claude comptées.
    pub replies: u32,
}

impl Totals {
    pub fn total(&self) -> u64 {
        self.input + self.output + self.cache_write + self.cache_read
    }

    fn add(&mut self, o: &Totals) {
        self.input += o.input;
        self.output += o.output;
        self.cache_write += o.cache_write;
        self.cache_read += o.cache_read;
        self.replies += o.replies;
    }
}

/// Ce que montre le plugin.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Snapshot {
    pub today: Totals,
    /// Conversation la plus récente (tout son historique).
    pub session: Totals,
}

#[derive(Clone)]
pub struct ClaudeUsage {
    snap: Arc<Mutex<Option<Snapshot>>>,
    wanted: Arc<AtomicBool>,
    started: Arc<AtomicBool>,
}

impl Default for ClaudeUsage {
    fn default() -> Self {
        Self {
            snap: Arc::new(Mutex::new(None)),
            wanted: Arc::new(AtomicBool::new(false)),
            started: Arc::new(AtomicBool::new(false)),
        }
    }
}

impl ClaudeUsage {
    pub fn current(&self) -> Option<Snapshot> {
        *self.snap.lock().unwrap()
    }

    /// Indique si le compteur est affiché ; démarre le fil de lecture au premier besoin.
    pub fn set_wanted(&self, wanted: bool) {
        self.wanted.store(wanted, Ordering::Relaxed);
        if wanted && !self.started.swap(true, Ordering::Relaxed) {
            let (snap, wanted) = (self.snap.clone(), self.wanted.clone());
            std::thread::Builder::new()
                .name("tokens-claude".into())
                .spawn(move || {
                    let mut scanner = Scanner::default();
                    loop {
                        if wanted.load(Ordering::Relaxed) {
                            if let Some(root) = projects_dir() {
                                let s = scanner.scan(&root, now_secs(), local_midnight());
                                *snap.lock().unwrap() = Some(s);
                            }
                        }
                        std::thread::sleep(PERIOD);
                    }
                })
                .ok();
        }
    }
}

/// `%USERPROFILE%\.claude\projects` (ou `CLAUDE_CONFIG_DIR\projects` s'il est défini).
fn projects_dir() -> Option<PathBuf> {
    let base = std::env::var_os("CLAUDE_CONFIG_DIR")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("USERPROFILE").map(|h| PathBuf::from(h).join(".claude")))?;
    let dir = base.join("projects");
    dir.is_dir().then_some(dir)
}

fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// Minuit (heure locale) d'aujourd'hui, en secondes depuis 1970 (UTC).
fn local_midnight() -> u64 {
    let now = now_secs();
    let t = crate::clock::now();
    let since_midnight = t.hour as u64 * 3600 + t.minute as u64 * 60 + now % 60;
    now.saturating_sub(since_midnight)
}

/// `2026-12-07T22:32:27.368Z` → secondes depuis 1970 (UTC).
pub fn parse_timestamp(ts: &str) -> Option<u64> {
    let b = ts.as_bytes();
    if b.len() < 19 || b[4] != b'-' || b[10] != b'T' {
        return None;
    }
    let num = |r: std::ops::Range<usize>| ts.get(r)?.parse::<i64>().ok();
    let (y, m, d) = (num(0..4)?, num(5..7)?, num(8..10)?);
    let (hh, mm, ss) = (num(11..13)?, num(14..16)?, num(17..19)?);
    // Jours depuis 1970 (algorithme « days from civil » de H. Hinnant).
    let y2 = if m <= 2 { y - 1 } else { y };
    let era = y2.div_euclid(400);
    let yoe = y2 - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    u64::try_from(days * 86400 + hh * 3600 + mm * 60 + ss).ok()
}

/// Une réponse de Claude trouvée dans une ligne du journal : (identifiant, instant, tokens).
fn parse_line(line: &str) -> Option<(String, u64, Totals)> {
    // Les lignes sans « usage » (messages, résultats d'outils parfois énormes) ne sont pas décodées.
    if !line.contains("\"usage\"") {
        return None;
    }
    let v: serde_json::Value = serde_json::from_str(line).ok()?;
    if v.get("type")?.as_str()? != "assistant" {
        return None;
    }
    let msg = v.get("message")?;
    let id = msg.get("id")?.as_str()?.to_string();
    let at = parse_timestamp(v.get("timestamp")?.as_str()?)?;
    let u = msg.get("usage")?;
    let n = |k: &str| u.get(k).and_then(|x| x.as_u64()).unwrap_or(0);
    let totals = Totals {
        input: n("input_tokens"),
        output: n("output_tokens"),
        cache_write: n("cache_creation_input_tokens"),
        cache_read: n("cache_read_input_tokens"),
        replies: 1,
    };
    Some((id, at, totals))
}

#[derive(Default)]
struct FileState {
    /// Octets déjà lus.
    offset: u64,
    /// Fin de ligne pas encore complète à la lecture précédente.
    partial: String,
    all: Totals,
    today: Totals,
    /// Jour (minuit local) auquel `today` se rapporte.
    day: u64,
    /// Une réponse est écrite sur plusieurs lignes avec le même identifiant : on ne la compte qu'une fois.
    seen: HashSet<String>,
}

#[derive(Default)]
struct Scanner {
    files: HashMap<PathBuf, FileState>,
}

impl Scanner {
    fn scan(&mut self, root: &Path, now: u64, midnight: u64) -> Snapshot {
        let mut found = Vec::new();
        collect(root, 0, &mut found);
        // Conversation en cours = fichier principal (pas un sous-agent) modifié le plus récemment.
        let latest = found
            .iter()
            .filter(|(p, _)| p.parent().and_then(|d| d.parent()) == Some(root))
            .max_by_key(|(_, t)| *t)
            .map(|(p, _)| p.clone());
        let mut snap = Snapshot::default();
        for (path, modified) in &found {
            let is_latest = latest.as_ref() == Some(path);
            let touched_today = *modified >= midnight;
            if !touched_today && !is_latest && !self.files.contains_key(path) {
                continue;
            }
            let state = self.files.entry(path.clone()).or_default();
            if state.day != midnight {
                state.day = midnight;
                state.today = Totals::default();
            }
            read_new_lines(path, state, midnight, now);
            snap.today.add(&state.today);
            if is_latest {
                snap.session = state.all;
            }
        }
        // Fichiers supprimés entre-temps : oubliés.
        let alive: HashSet<&PathBuf> = found.iter().map(|(p, _)| p).collect();
        self.files.retain(|p, _| alive.contains(p));
        snap
    }
}

/// Fichiers `.jsonl` sous `dir` (2 niveaux de sous-dossiers au plus), avec leur date de modification.
fn collect(dir: &Path, depth: u8, out: &mut Vec<(PathBuf, u64)>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for e in entries.flatten() {
        let path = e.path();
        let Ok(meta) = e.metadata() else { continue };
        if meta.is_dir() {
            if depth < 3 {
                collect(&path, depth + 1, out);
            }
        } else if path.extension().is_some_and(|x| x == "jsonl") {
            let modified =
                meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map(|d| d.as_secs()).unwrap_or(0);
            out.push((path, modified));
        }
    }
}

fn read_new_lines(path: &Path, state: &mut FileState, midnight: u64, now: u64) {
    let Ok(mut file) = std::fs::File::open(path) else { return };
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    if len < state.offset {
        // Fichier réécrit plus court : on repart de zéro.
        *state = FileState { day: state.day, ..Default::default() };
    }
    if len == state.offset || file.seek(SeekFrom::Start(state.offset)).is_err() {
        return;
    }
    let mut buf = Vec::with_capacity((len - state.offset) as usize);
    if file.take(len - state.offset).read_to_end(&mut buf).is_err() {
        return;
    }
    state.offset += buf.len() as u64;
    let mut text = std::mem::take(&mut state.partial);
    text.push_str(&String::from_utf8_lossy(&buf));
    let mut lines: Vec<&str> = text.split('\n').collect();
    // La dernière ligne peut être en cours d'écriture : gardée pour la prochaine fois.
    state.partial = lines.pop().unwrap_or("").to_string();
    for line in lines {
        let Some((id, at, t)) = parse_line(line) else { continue };
        if !state.seen.insert(id) {
            continue;
        }
        state.all.add(&t);
        if at >= midnight && at <= now + 3600 {
            state.today.add(&t);
        }
    }
}

/// 850 → « 850 », 1 234 → « 1,2 k », 85 300 → « 85 k », 2 400 000 → « 2,4 M », 1,2 milliard → « 1,2 Md ».
pub fn short(n: u64) -> String {
    let fmt = |v: f64, unit: &str| {
        if v >= 10.0 { format!("{} {unit}", v.round() as u64) } else { format!("{v:.1} {unit}").replace('.', ",") }
    };
    match n {
        0..=999 => n.to_string(),
        1_000..=999_999 => fmt(n as f64 / 1e3, "k"),
        1_000_000..=999_999_999 => fmt(n as f64 / 1e6, "M"),
        _ => fmt(n as f64 / 1e9, "Md"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn horodatage() {
        assert_eq!(parse_timestamp("1970-01-01T00:00:00.000Z"), Some(0));
        assert_eq!(parse_timestamp("2026-12-07T22:32:27.368Z"), Some(1_796_682_747));
        assert_eq!(parse_timestamp("pas une date"), None);
    }

    #[test]
    fn nombres_courts() {
        assert_eq!(short(850), "850");
        assert_eq!(short(1_234), "1,2 k");
        assert_eq!(short(85_300), "85 k");
        assert_eq!(short(2_400_000), "2,4 M");
        assert_eq!(short(24_000_000), "24 M");
        assert_eq!(short(1_200_000_000), "1,2 Md");
    }

    fn line(id: &str, ts: &str, input: u64, output: u64) -> String {
        format!(
            r#"{{"type":"assistant","timestamp":"{ts}","message":{{"id":"{id}","model":"claude-opus-5-5","usage":{{"input_tokens":{input},"output_tokens":{output},"cache_creation_input_tokens":10,"cache_read_input_tokens":100}}}}}}"#
        )
    }

    #[test]
    fn lecture_incrementale_doublons_et_jour() {
        let root = std::env::temp_dir().join(format!("tokens-claude-{}", std::process::id()));
        let proj = root.join("C--dev");
        std::fs::create_dir_all(&proj).unwrap();
        let file = proj.join("conv.jsonl");
        let midnight = parse_timestamp("2026-12-07T00:00:00Z").unwrap();
        let now = parse_timestamp("2026-12-07T12:00:00Z").unwrap();
        // Hier (compte pour la conversation, pas pour aujourd'hui), puis une réponse écrite sur
        // deux lignes (même identifiant), puis une ligne coupée en cours d'écriture.
        let text = format!(
            "{}\n{}\n{}\n{{\"type\":\"user\",\"message\":{{\"content\":\"salut\"}}}}\n{}",
            line("a", "2026-12-06T23:00:00Z", 5, 5),
            line("b", "2026-12-07T09:00:00Z", 3, 7),
            line("b", "2026-12-07T09:00:01Z", 3, 7),
            &line("c", "2026-12-07T10:00:00Z", 1, 1)[..40],
        );
        std::fs::write(&file, &text).unwrap();
        let mut s = Scanner::default();
        let snap = s.scan(&root, now, midnight);
        assert_eq!(snap.today, Totals { input: 3, output: 7, cache_write: 10, cache_read: 100, replies: 1 });
        assert_eq!(snap.session.replies, 2);
        // La fin de la ligne coupée arrive : la réponse « c » est comptée une seule fois.
        let rest = &line("c", "2026-12-07T10:00:00Z", 1, 1)[40..];
        let mut f = std::fs::OpenOptions::new().append(true).open(&file).unwrap();
        std::io::Write::write_all(&mut f, format!("{rest}\n").as_bytes()).unwrap();
        drop(f);
        let snap = s.scan(&root, now, midnight);
        assert_eq!(snap.today.replies, 2);
        assert_eq!(snap.today.input, 4);
        assert_eq!(snap.today.total(), 4 + 8 + 20 + 200);
        let _ = std::fs::remove_dir_all(root);
    }
}
