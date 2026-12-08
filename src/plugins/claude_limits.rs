//! Plugin « Limites Claude » : la roue d'utilisation de l'abonnement Claude (limite de 5 heures et
//! limite hebdomadaire), comme dans le menu de l'appli Claude.
//!
//! Source officielle : la « barre d'état » de Claude Code (version terminal). Claude Code lance
//! `soomfon-deck.exe --claude-statusline` en lui donnant, en JSON, `rate_limits.five_hour` et
//! `rate_limits.seven_day` (`used_percentage`, `resets_at`) ; la commande les note dans
//! `%APPDATA%\soomfon-deck\claude-limits.json` et affiche une ligne courte dans le terminal.
//! Le démon relit ce fichier quand il change. Les chiffres ne bougent donc que quand on se sert de
//! Claude Code dans un terminal (l'appli de bureau ne lance pas la barre d'état).

use std::{
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};

const FILE: &str = "claude-limits.json";

/// Une fenêtre de limite : % utilisé et instant de remise à zéro (secondes depuis 1970).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Window {
    pub pct: f32,
    pub resets_at: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct Limits {
    pub five_hour: Option<Window>,
    pub seven_day: Option<Window>,
}

impl Limits {
    /// Une fenêtre dont l'heure de remise à zéro est passée repart à 0 %.
    pub fn at(&self, now: u64) -> Limits {
        let fresh = |w: Option<Window>| w.map(|w| if now >= w.resets_at { Window { pct: 0.0, ..w } } else { w });
        Limits { five_hour: fresh(self.five_hour), seven_day: fresh(self.seven_day) }
    }

    pub fn is_empty(&self) -> bool {
        self.five_hour.is_none() && self.seven_day.is_none()
    }
}

fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn window(v: &serde_json::Value) -> Option<Window> {
    Some(Window {
        pct: v.get("used_percentage")?.as_f64()?.clamp(0.0, 100.0) as f32,
        resets_at: v.get("resets_at")?.as_u64()?,
    })
}

/// Lit les limites dans le JSON de la barre d'état de Claude Code.
pub fn parse_statusline(input: &str) -> Limits {
    let v: serde_json::Value = serde_json::from_str(input).unwrap_or_default();
    let r = &v["rate_limits"];
    Limits { five_hour: window(&r["five_hour"]), seven_day: window(&r["seven_day"]) }
}

/// Texte de la barre d'état dans le terminal.
pub fn status_text(l: &Limits) -> String {
    let pct = |w: Option<Window>| w.map(|w| format!("{} %", w.pct.round() as u32)).unwrap_or_else(|| "–".into());
    format!("Claude · 5 h : {} · semaine : {}", pct(l.five_hour), pct(l.seven_day))
}

/// Appelé par la barre d'état : garde les nouvelles limites (si Claude Code en donne) et renvoie
/// la ligne à afficher dans le terminal.
pub fn record(app_dir: &Path, input: &str) -> String {
    let path = app_dir.join(FILE);
    let new = parse_statusline(input);
    if new.is_empty() {
        // Pas encore de chiffres (début de session) : on garde les derniers connus.
        return status_text(&read(&path).at(now_secs()));
    }
    let _ = std::fs::create_dir_all(app_dir);
    let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
    if std::fs::write(&tmp, serde_json::to_string(&new).unwrap_or_default()).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
    status_text(&new)
}

fn read(path: &Path) -> Limits {
    std::fs::read_to_string(path).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}

/// Côté démon : relit le fichier quand il change.
pub struct Watcher {
    path: PathBuf,
    modified: Option<SystemTime>,
    limits: Limits,
}

impl Watcher {
    pub fn new(app_dir: &Path) -> Self {
        let mut w = Self { path: app_dir.join(FILE), modified: None, limits: Limits::default() };
        w.refresh();
        w
    }

    pub fn refresh(&mut self) {
        let modified = std::fs::metadata(&self.path).and_then(|m| m.modified()).ok();
        if modified != self.modified {
            self.modified = modified;
            self.limits = read(&self.path);
        }
    }

    /// Limites à afficher (fenêtres échues remises à 0 %). `None` = jamais reçues.
    pub fn view(&self) -> Option<Limits> {
        (!self.limits.is_empty()).then(|| self.limits.at(now_secs()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXEMPLE: &str = r#"{"model":{"display_name":"Opus"},"rate_limits":{"five_hour":{"used_percentage":23.5,"resets_at":1738425600},"seven_day":{"used_percentage":41.2,"resets_at":1738857600}}}"#;

    #[test]
    fn lecture_du_json_de_claude_code() {
        let l = parse_statusline(EXEMPLE);
        assert_eq!(l.five_hour, Some(Window { pct: 23.5, resets_at: 1738425600 }));
        assert_eq!(l.seven_day.unwrap().pct, 41.2);
        assert_eq!(status_text(&l), "Claude · 5 h : 24 % · semaine : 41 %");
        // Fenêtre absente (pas encore de réponse dans la session) : rien d'inventé.
        let vide = parse_statusline(r#"{"model":{}}"#);
        assert!(vide.is_empty());
        assert_eq!(status_text(&vide), "Claude · 5 h : – · semaine : –");
    }

    #[test]
    fn remise_a_zero_apres_l_heure() {
        let l = parse_statusline(EXEMPLE);
        assert_eq!(l.at(1738425600 - 1).five_hour.unwrap().pct, 23.5);
        assert_eq!(l.at(1738425600).five_hour.unwrap().pct, 0.0);
        assert_eq!(l.at(1738425600).seven_day.unwrap().pct, 41.2);
    }

    #[test]
    fn fichier_garde_les_derniers_chiffres() {
        let dir = std::env::temp_dir().join(format!("limites-claude-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut w = Watcher::new(&dir);
        assert_eq!(w.view(), None);
        record(&dir, EXEMPLE);
        w.refresh();
        assert!(w.view().is_some());
        // Un appel sans chiffres ne les efface pas.
        let texte = record(&dir, r#"{"model":{}}"#);
        assert!(texte.contains("%") || texte.contains("–"));
        w.modified = None;
        w.refresh();
        assert!(w.view().is_some());
        let _ = std::fs::remove_dir_all(dir);
    }
}
