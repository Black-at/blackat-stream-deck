//! Cœur de l'application : état, navigation (racine → dossier → Retour) et apparence des touches.
//!
//! Tout passe par une seule boucle d'événements : appuis, nouvelles d'OBS, config rechargée,
//! battement du chrono. Après chaque événement, on recalcule les 15 touches de la page
//! courante et les 3 cases de l'écran latéral ; seules celles qui changent partent en USB
//! (voir device.rs).

use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use tokio::{sync::mpsc::UnboundedSender, time::Instant};

use crate::{
    clock,
    config::{Action, Config, KeyConfig, SideWidget},
    device::{DeviceHandle, Frame},
    layout::{BACK_POS, KEYS, SLOTS},
    media::{self, NowPlaying},
    obs::{ObsCommand, ObsUpdate, Snapshot, WatchList},
    plugins::{
        big_image::{self, Loaded},
        claude_limits,
        claude_status,
        claude_usage::ClaudeUsage,
        counter::Counters,
        countdown::{self, Countdowns},
        hotkey, launch,
        mic::Mic,
        sound,
        system::Sampler,
        text,
    },
    streamerbot::SbCommand,
    render::{KeyImage, KeyVisual, Renderer},
    visuals::{
        ACTIVE_RED, PAUSED_AMBER, SideState, back_visual, base_visual, claude_limits_visual, claude_status_visual,
        claude_tokens_visual,
        counter_visual, countdown_visual, mic_visual, side_visual, system_visual,
    },
};

/// Tout ce qui peut réveiller la boucle principale.
#[derive(Debug)]
pub enum AppEvent {
    Key(usize),
    DeviceConnected,
    DeviceDisconnected,
    Obs(ObsUpdate),
    ConfigReloaded(Box<Config>),
    /// Streamer.bot joignable ou non.
    Streamerbot(bool),
    /// Musique en cours (écran latéral).
    Music(Option<NowPlaying>),
    /// Grande image chargée (ou erreur), pour la demande n° `token`.
    BigImage { token: u64, key: OverlayKey, result: Result<Arc<Loaded>, String> },
}

/// Identifie une grande image découpée : fichier, écran de droite inclus, date du fichier.
pub type OverlayKey = (String, bool, Option<std::time::SystemTime>);

/// Grande image affichée sur le boîtier.
struct Overlay {
    loaded: Arc<Loaded>,
    shown: Instant,
}

/// Page affichée.
#[derive(Debug, Clone, Copy, PartialEq)]
enum PageRef {
    Root,
    /// Dossier défini dans la config (index de page).
    Folder(usize),
    /// Dossier généré à partir des scènes OBS.
    Scenes,
}

/// État d'OBS tel que connu de l'app.
#[derive(Debug, Default)]
struct ObsState {
    connected: bool,
    program_scene: Option<String>,
    scenes: Vec<String>,
    record_active: bool,
    record_paused: bool,
    stream_active: bool,
    stream_started: Option<Instant>,
    replay_active: bool,
    mutes: HashMap<String, bool>,
    sources: HashMap<(String, String), bool>,
}

pub struct App {
    cfg: Config,
    renderer: Renderer,
    icons_dir: std::path::PathBuf,
    page: PageRef,
    obs: ObsState,
    device: Option<DeviceHandle>,
    obs_tx: UnboundedSender<ObsCommand>,
    sb_tx: UnboundedSender<SbCommand>,
    /// Streamer.bot joignable (les touches Streamer.bot sont grisées sinon).
    sb_ok: bool,
    music: Option<NowPlaying>,
    /// Vrai si une case de l'écran latéral affiche la musique (le suivi ne tourne qu'alors).
    music_wanted: Arc<AtomicBool>,
    countdowns: Countdowns,
    counters: Counters,
    mic: Mic,
    /// Charge du PC, mesurée chaque seconde seulement quand elle est affichée.
    system: Sampler,
    /// Tokens de Claude Code (lus dans ses fichiers, seulement quand c'est affiché).
    claude_usage: ClaudeUsage,
    /// Statut de Claude Code (écrit par ses hooks).
    claude_status: claude_status::Watcher,
    /// Limites de l'abonnement Claude (écrites par la barre d'état de Claude Code).
    claude_limits: claude_limits::Watcher,
    /// Pour recevoir le résultat des chargements faits dans un autre fil.
    events: UnboundedSender<AppEvent>,
    /// Grande image affichée (elle remplace l'affichage normal des cases qu'elle couvre).
    overlay: Option<Overlay>,
    /// Chargement de grande image en cours (n° de la demande).
    overlay_loading: Option<u64>,
    overlay_token: u64,
    /// Dernière grande image chargée : (fichier, écran de droite, date du fichier) → image découpée.
    overlay_cache: Option<(OverlayKey, Arc<Loaded>)>,
}

impl App {
    pub fn new(
        cfg: Config,
        icons_dir: std::path::PathBuf,
        obs_tx: UnboundedSender<ObsCommand>,
        sb_tx: UnboundedSender<SbCommand>,
        events: UnboundedSender<AppEvent>,
    ) -> Self {
        let renderer = Renderer::new(icons_dir.clone(), cfg.jpeg_quality);
        let music_wanted = Arc::new(AtomicBool::new(cfg.side.contains(&SideWidget::Music)));
        let mut app = Self {
            cfg,
            renderer,
            icons_dir,
            page: PageRef::Root,
            obs: ObsState::default(),
            device: None,
            obs_tx,
            sb_tx,
            sb_ok: false,
            music: None,
            music_wanted,
            countdowns: Countdowns::default(),
            counters: Counters::load(&crate::config::app_dir()),
            mic: Mic::default(),
            system: Sampler::default(),
            claude_usage: ClaudeUsage::default(),
            claude_status: claude_status::Watcher::new(&crate::config::app_dir()),
            claude_limits: claude_limits::Watcher::new(&crate::config::app_dir()),
            events,
            overlay: None,
            overlay_loading: None,
            overlay_token: 0,
            overlay_cache: None,
        };
        app.send_watch_list();
        app.update_watchers();
        app
    }

    /// Calcule la première frame (avant que la tâche boîtier existe).
    pub fn initial_frame(&mut self) -> Frame {
        self.frame()
    }

    pub fn attach_device(&mut self, device: DeviceHandle) {
        self.device = Some(device);
    }

    pub fn take_device(&mut self) -> Option<DeviceHandle> {
        self.device.take()
    }

    pub fn brightness(&self) -> u8 {
        self.cfg.brightness
    }

    /// Drapeau lu par le suivi de la musique (media::watch_now_playing).
    pub fn music_flag(&self) -> Arc<AtomicBool> {
        self.music_wanted.clone()
    }

    /// Rythme du battement : 1 s pendant un GIF de grande image, 1 s si un chrono, l'horloge…
    /// est affiché, aucun sinon (le démon dort).
    pub fn tick_period(&self) -> Option<std::time::Duration> {
        if self.overlay.as_ref().is_some_and(|o| o.loaded.animated()) {
            Some(std::time::Duration::from_millis(big_image::FRAME_MS))
        } else if self.needs_tick() {
            Some(std::time::Duration::from_secs(1))
        } else {
            None
        }
    }

    /// Faut-il un battement de 1 s ? (chrono du live visible, ou horloge sur l'écran latéral)
    fn needs_tick(&self) -> bool {
        let side = |w: SideWidget| self.cfg.side.contains(&w);
        side(SideWidget::Clock)
            || self.countdowns.active()
            || self.shows_system()
            || self.shows_mic()
            || self.shows_claude_usage()
            || self.shows_claude_status()
            || self.shows_claude_limits()
            || (self.obs.stream_active
                && (side(SideWidget::StreamTimer)
                    || self.current_keys().iter().any(|k| matches!(k.action, Action::StreamTimer))))
    }

    pub fn handle(&mut self, event: AppEvent) {
        let page = self.page;
        match event {
            AppEvent::Key(pos) => self.on_key(pos),
            AppEvent::DeviceConnected => log::debug!("Boîtier prêt"),
            AppEvent::DeviceDisconnected => {
                // Un GIF qui tournait quand le boîtier a décroché : on l'arrête, sinon il le
                // ferait décrocher à nouveau dès la reconnexion.
                if self.overlay.as_ref().is_some_and(|o| o.loaded.animated()) {
                    self.overlay = None;
                    log::warn!("Grande image (GIF) arrêtée : le boîtier ne suivait plus");
                }
            }
            AppEvent::Obs(update) => self.on_obs(update),
            AppEvent::ConfigReloaded(cfg) => self.on_config(*cfg),
            AppEvent::Streamerbot(ok) => self.sb_ok = ok,
            AppEvent::Music(now) => self.music = now,
            AppEvent::BigImage { token, key, result } => self.on_big_image(token, key, result),
        }
        if self.page != page {
            self.update_watchers();
        }
        self.redraw();
    }

    /// Battement du chrono (1 Hz).
    pub fn tick(&mut self) {
        if self.countdowns.tick(Instant::now()) > 0 {
            log::info!("Compte à rebours terminé");
            sound::chime();
        }
        if self.shows_system() {
            self.system.sample();
        }
        if self.shows_claude_status() {
            self.claude_status.refresh();
        }
        if self.shows_claude_limits() {
            self.claude_limits.refresh();
        }
        self.redraw();
    }

    /// La charge du PC est-elle affichée (page courante ou écran latéral) ?
    fn shows_system(&self) -> bool {
        self.cfg.side.contains(&SideWidget::System)
            || self.current_keys().iter().any(|k| matches!(k.action, Action::SystemInfo))
    }

    /// Les tokens de Claude sont-ils affichés ?
    fn shows_claude_usage(&self) -> bool {
        self.cfg.side.contains(&SideWidget::ClaudeTokens)
            || self.current_keys().iter().any(|k| matches!(k.action, Action::ClaudeTokens { .. }))
    }

    /// Le statut de Claude est-il affiché ?
    fn shows_claude_status(&self) -> bool {
        self.cfg.side.contains(&SideWidget::ClaudeStatus)
            || self.current_keys().iter().any(|k| matches!(k.action, Action::ClaudeStatus))
    }

    /// La roue des limites Claude est-elle affichée ?
    fn shows_claude_limits(&self) -> bool {
        self.cfg.side.contains(&SideWidget::ClaudeLimits)
            || self.current_keys().iter().any(|k| matches!(k.action, Action::ClaudeLimits))
    }

    /// L'état du micro Windows est-il affiché ?
    fn shows_mic(&self) -> bool {
        self.cfg.side.contains(&SideWidget::Mic) || self.current_keys().iter().any(|k| matches!(k.action, Action::MicMute))
    }

    /// Démarre / met en pause les mesures selon ce qui est affiché (après un changement de page ou de config).
    fn update_watchers(&mut self) {
        self.mic.set_wanted(self.shows_mic());
        self.claude_usage.set_wanted(self.shows_claude_usage());
        if self.shows_claude_status() {
            self.claude_status.refresh();
        }
        if !self.shows_system() {
            self.system.reset();
        } else if self.system.current().is_none() {
            self.system.sample();
        }
    }

    // ── Appuis ──────────────────────────────────────────────────────────────

    fn on_key(&mut self, pos: usize) {
        // Grande image affichée (ou en chargement) : n'importe quel appui la retire, sans rien déclencher.
        if self.overlay.take().is_some() || self.overlay_loading.take().is_some() {
            log::info!("Grande image retirée");
            return;
        }
        if self.page != PageRef::Root && pos == BACK_POS {
            log::debug!("Retour à la racine");
            self.page = PageRef::Root;
            return;
        }

        let Some(key) = self.current_keys().into_iter().find(|k| k.pos == pos) else { return };
        log::debug!("Touche {pos} : {:?}", key.action);

        match key.action {
            Action::Folder { page } => {
                if let Some(index) = self.cfg.page_index(&page) {
                    self.page = PageRef::Folder(index);
                }
            }
            Action::ObsScenesFolder => self.page = PageRef::Scenes,
            Action::StreamTimer | Action::None => {}
            Action::ObsScene { scene } => self.send(ObsCommand::SetScene(scene)),
            Action::ObsRecord => self.send(ObsCommand::ToggleRecord),
            Action::ObsRecordPause => self.send(ObsCommand::ToggleRecordPause),
            Action::ObsStream => self.send(ObsCommand::ToggleStream),
            Action::ObsMedia { input } => self.send(ObsCommand::RestartMedia(input)),
            Action::ObsMute { input } => self.send(ObsCommand::ToggleMute(input)),
            Action::ObsSource { scene, source } => self.send(ObsCommand::ToggleSource { scene, source }),
            Action::ObsReplaySave => self.send(ObsCommand::SaveReplay),
            Action::Media { key } => media::press(key),
            Action::Streamerbot { action } => {
                if action.trim().is_empty() {
                    log::warn!("Touche Streamer.bot sans action choisie");
                } else {
                    let _ = self.sb_tx.send(SbCommand::Run(action));
                }
            }
            Action::Hotkey { keys } => hotkey::send(&keys),
            Action::Launch { target, args } => launch::open(&target, &args),
            Action::Sound { file, volume } => sound::play(&file, volume),
            Action::Countdown { seconds } => {
                if let Some(page) = self.page_index() {
                    self.countdowns.press((page, pos), seconds, Instant::now());
                }
            }
            Action::Text { text, enter } => text::type_text(&text, enter),
            Action::Counter { name, step } => {
                let value = self.counters.press(&name, step);
                log::info!("Compteur « {} » : {value}", name.trim());
            }
            Action::MicMute => self.mic.toggle(),
            Action::SystemInfo => {}
            Action::BigImage { file, side } => self.show_big_image(&file, side),
            // Affichage seul.
            Action::ClaudeTokens { .. } | Action::ClaudeStatus | Action::ClaudeLimits => {}
        }
    }

    /// Affiche la grande image : tout de suite si elle est déjà découpée, sinon après un
    /// chargement fait dans un autre fil (le boîtier reste réactif pendant ce temps).
    fn show_big_image(&mut self, file: &str, side: bool) {
        if file.trim().is_empty() {
            log::warn!("Touche « Grande image » sans image choisie");
            return;
        }
        let modified = std::fs::metadata(file.trim().trim_matches('"')).and_then(|m| m.modified()).ok();
        let key = (file.to_string(), side, modified);
        if let Some((cached, loaded)) = &self.overlay_cache {
            if *cached == key {
                self.overlay = Some(Overlay { loaded: loaded.clone(), shown: Instant::now() });
                return;
            }
        }
        self.overlay_token += 1;
        let token = self.overlay_token;
        self.overlay_loading = Some(token);
        let (events, file, quality) = (self.events.clone(), file.to_string(), self.cfg.jpeg_quality);
        std::thread::spawn(move || {
            let result = big_image::load(&file, side, quality).map_err(|e| format!("« {file} » : {e}"));
            let _ = events.send(AppEvent::BigImage { token, key, result });
        });
    }

    fn on_big_image(&mut self, token: u64, key: OverlayKey, result: Result<Arc<Loaded>, String>) {
        // Demande annulée entre-temps (un appui pendant le chargement) : on ignore.
        if self.overlay_loading != Some(token) {
            return;
        }
        self.overlay_loading = None;
        match result {
            Ok(loaded) => {
                log::info!(
                    "Grande image affichée ({})",
                    if loaded.animated() { format!("GIF, {} images", loaded.frames.len()) } else { "image fixe".into() }
                );
                self.overlay_cache = Some((key, loaded.clone()));
                self.overlay = Some(Overlay { loaded, shown: Instant::now() });
            }
            Err(e) => log::warn!("Grande image {e}"),
        }
    }

    /// Index (dans la config) de la page affichée ; `None` pour le dossier automatique des scènes.
    fn page_index(&self) -> Option<usize> {
        match self.page {
            PageRef::Root => Some(0),
            PageRef::Folder(i) => Some(i),
            PageRef::Scenes => None,
        }
    }

    fn send(&self, cmd: ObsCommand) {
        if !self.obs.connected {
            log::warn!("OBS n'est pas connecté : action ignorée");
            return;
        }
        let _ = self.obs_tx.send(cmd);
    }

    // ── OBS ─────────────────────────────────────────────────────────────────

    fn on_obs(&mut self, update: ObsUpdate) {
        let o = &mut self.obs;
        match update {
            ObsUpdate::Connected(snap) => apply_snapshot(o, snap),
            ObsUpdate::Disconnected => *o = ObsState::default(),
            ObsUpdate::ProgramScene(scene) => o.program_scene = Some(scene),
            ObsUpdate::SceneList(scenes) => o.scenes = scenes,
            ObsUpdate::Record { active, paused } => {
                o.record_active = active;
                o.record_paused = active && paused;
            }
            ObsUpdate::Stream { active, started } => {
                o.stream_active = active;
                o.stream_started = started;
            }
            ObsUpdate::Mute { input, muted } => {
                o.mutes.insert(input, muted);
            }
            ObsUpdate::Source { scene, source, enabled } => {
                o.sources.insert((scene, source), enabled);
            }
            ObsUpdate::ReplayBuffer(active) => o.replay_active = active,
        }
    }

    // ── Config ──────────────────────────────────────────────────────────────

    fn on_config(&mut self, cfg: Config) {
        log::info!("Config rechargée");
        let obs_changed = cfg.obs != self.cfg.obs;
        if cfg.streamerbot != self.cfg.streamerbot {
            let _ = self.sb_tx.send(SbCommand::Settings(cfg.streamerbot.clone()));
        }
        let icons_dir = cfg.icons_dir.clone().unwrap_or_else(|| self.icons_dir.clone());
        self.renderer.reset(icons_dir, cfg.jpeg_quality);
        if let Some(device) = &self.device {
            let _ = device.brightness.send(cfg.brightness);
        }
        // La page ouverte a pu disparaître : on revient à la racine dans ce cas.
        if let PageRef::Folder(i) = self.page {
            if i >= cfg.pages.len() {
                self.page = PageRef::Root;
            }
        }
        if obs_changed {
            let _ = self.obs_tx.send(ObsCommand::Settings(cfg.obs.clone()));
        }
        let wants_music = cfg.side.contains(&SideWidget::Music);
        self.music_wanted.store(wants_music, Ordering::Relaxed);
        if !wants_music {
            self.music = None;
        }
        // Décomptes des touches supprimées ou changées : oubliés.
        self.countdowns.retain(|(page, pos)| {
            cfg.pages.get(page).is_some_and(|p| {
                p.keys.iter().any(|k| k.pos == pos && matches!(k.action, Action::Countdown { .. }))
            })
        });
        self.cfg = cfg;
        self.send_watch_list();
        self.update_watchers();
    }

    /// Indique à la tâche OBS quelles entrées / sources suivre.
    fn send_watch_list(&self) {
        let mut list = WatchList { inputs: HashSet::new(), sources: HashSet::new() };
        for page in &self.cfg.pages {
            for key in &page.keys {
                match &key.action {
                    Action::ObsMute { input } => {
                        list.inputs.insert(input.clone());
                    }
                    Action::ObsSource { scene, source } => {
                        list.sources.insert((scene.clone(), source.clone()));
                    }
                    _ => {}
                }
            }
        }
        let _ = self.obs_tx.send(ObsCommand::Watch(list));
    }

    // ── Affichage ───────────────────────────────────────────────────────────

    /// Touches de la page courante (le Retour est ajouté à part).
    fn current_keys(&self) -> Vec<KeyConfig> {
        match self.page {
            PageRef::Root => self.cfg.pages[0].keys.clone(),
            PageRef::Folder(i) => self.cfg.pages.get(i).map(|p| p.keys.clone()).unwrap_or_default(),
            PageRef::Scenes => self
                .obs
                .scenes
                .iter()
                .take(KEYS - 1)
                .enumerate()
                .map(|(pos, scene)| KeyConfig {
                    pos,
                    icon: Some("obs/scene.svg".into()),
                    label: Some(scene.clone()),
                    color: None,
                    action: Action::ObsScene { scene: scene.clone() },
                })
                .collect(),
        }
    }

    fn redraw(&mut self) {
        let frame = self.frame();
        if let Some(device) = &self.device {
            device.frame.send_if_modified(|current| {
                let changed = current.iter().zip(frame.iter()).any(|(a, b)| !std::sync::Arc::ptr_eq(a, b));
                if changed {
                    *current = frame;
                }
                changed
            });
        }
    }

    fn frame(&mut self) -> Frame {
        let mut visuals: [KeyVisual; KEYS] = std::array::from_fn(|_| KeyVisual::blank());
        for key in self.current_keys() {
            if key.pos < KEYS {
                visuals[key.pos] = self.visual(&key);
            }
        }
        if self.page != PageRef::Root {
            visuals[BACK_POS] = back_visual();
        }
        let side: Vec<KeyVisual> =
            (0..SLOTS - KEYS).map(|i| self.side_visual(self.cfg.side.get(i).copied().unwrap_or(SideWidget::None))).collect();
        let mut images: [KeyImage; SLOTS] = std::array::from_fn(|i| {
            if i < KEYS { self.renderer.render(&visuals[i]) } else { self.renderer.render(&side[i - KEYS]) }
        });
        // Grande image : elle remplace les cases qu'elle couvre (image du GIF selon le temps écoulé).
        if let Some(o) = &self.overlay {
            let n = o.loaded.frames.len().max(1);
            let index = (o.shown.elapsed().as_millis() as u64 / big_image::FRAME_MS) as usize % n;
            for (slot, tile) in o.loaded.frames[index].iter().enumerate() {
                if let Some(tile) = tile {
                    images[slot] = tile.clone();
                }
            }
        }
        images
    }

    /// Case de l'écran latéral, avec l'état réel.
    fn side_visual(&self, widget: SideWidget) -> KeyVisual {
        let o = &self.obs;
        let state = SideState {
            music: self.music.as_ref(),
            stream_elapsed: o.stream_active.then(|| o.stream_started.map(|t| t.elapsed().as_secs()).unwrap_or(0)),
            scene: o.program_scene.as_deref(),
            obs_connected: o.connected,
            time: clock::now(),
            system: self.system.current(),
            mic_muted: self.mic.muted(),
            record_active: o.record_active,
            record_paused: o.record_paused,
            claude_today: self.claude_usage.current().map(|s| s.today),
            claude_status: self.claude_status.view(),
            claude_limits: self.claude_limits.view(),
        };
        side_visual(widget, &state)
    }

    /// Apparence d'une touche selon son action et l'état d'OBS.
    fn visual(&self, key: &KeyConfig) -> KeyVisual {
        let o = &self.obs;
        let mut v = base_visual(key);
        v.dim = key.action.needs_obs() && !o.connected;

        match &key.action {
            Action::ObsScene { scene } => {
                v.highlight = o.program_scene.as_deref() == Some(scene.as_str());
            }
            Action::ObsRecord if o.record_active => {
                v.bg = ACTIVE_RED;
                v.icon = Some("obs/record-stop.svg".into());
            }
            Action::ObsRecordPause if o.record_paused => {
                v.bg = PAUSED_AMBER;
                v.icon = Some("obs/record.svg".into());
                v.label = Some("Reprendre".into());
            }
            Action::ObsStream if o.stream_active => {
                v.bg = ACTIVE_RED;
                v.icon = Some("obs/live-stop.svg".into());
            }
            Action::StreamTimer => {
                if o.stream_active {
                    v.bg = ACTIVE_RED;
                    let elapsed = o.stream_started.map(|t| t.elapsed().as_secs()).unwrap_or(0);
                    v.big_text = Some(format_duration(elapsed));
                }
            }
            Action::ObsMute { input } if o.mutes.get(input).copied().unwrap_or(false) => {
                v.bg = ACTIVE_RED;
                v.icon = Some(muted_icon(key.icon.as_deref()));
            }
            // Replay buffer arrêté dans OBS : la sauvegarde est impossible, on grise.
            Action::ObsReplaySave => v.dim |= !o.replay_active,
            // Streamer.bot fermé : l'action ne pourrait pas partir.
            Action::Streamerbot { .. } => v.dim = !self.sb_ok,
            Action::Counter { name, .. } => return counter_visual(v, name, self.counters.get(name)),
            Action::MicMute => return mic_visual(self.mic.muted(), Some(v)),
            Action::SystemInfo => return system_visual(self.system.current(), v.bg),
            Action::ClaudeTokens { scope } => {
                let snap = self.claude_usage.current();
                let totals = match scope {
                    crate::config::ClaudeScope::Today => snap.map(|s| s.today),
                    crate::config::ClaudeScope::Session => snap.map(|s| s.session),
                };
                return claude_tokens_visual(totals, scope.short(), v.bg);
            }
            Action::ClaudeStatus => return claude_status_visual(self.claude_status.view()),
            Action::ClaudeLimits => return claude_limits_visual(self.claude_limits.view()),
            Action::Countdown { seconds } => {
                let view = match self.page_index() {
                    Some(page) => self.countdowns.view((page, key.pos), Instant::now()),
                    None => countdown::View::Idle,
                };
                return countdown_visual(v, view, *seconds);
            }
            Action::ObsSource { scene, source } => {
                let enabled = o.sources.get(&(scene.clone(), source.clone())).copied().unwrap_or(true);
                v.highlight = enabled;
                if !enabled {
                    v.icon = Some("obs/source-hide.svg".into());
                }
            }
            _ => {}
        }
        v
    }
}

fn apply_snapshot(o: &mut ObsState, s: Snapshot) {
    *o = ObsState {
        connected: true,
        program_scene: s.program_scene,
        scenes: s.scenes,
        record_active: s.record_active,
        record_paused: s.record_paused,
        stream_active: s.stream_active,
        stream_started: s.stream_started,
        replay_active: s.replay_active,
        mutes: s.mutes,
        sources: s.sources,
    };
}

/// Icône « coupée » correspondant à l'icône configurée.
fn muted_icon(icon: Option<&str>) -> String {
    match icon {
        Some(i) if i.contains("speaker") => "obs/speaker-off.svg".into(),
        _ => "obs/mic-off.svg".into(),
    }
}

/// 75 s → "01:15", 3725 s → "1:02:05".
pub fn format_duration(secs: u64) -> String {
    let (h, m, s) = (secs / 3600, (secs / 60) % 60, secs % 60);
    if h > 0 { format!("{h}:{m:02}:{s:02}") } else { format!("{m:02}:{s:02}") }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chrono() {
        assert_eq!(format_duration(0), "00:00");
        assert_eq!(format_duration(75), "01:15");
        assert_eq!(format_duration(3725), "1:02:05");
    }

    #[test]
    fn icone_coupee() {
        assert_eq!(muted_icon(Some("obs/speaker.svg")), "obs/speaker-off.svg");
        assert_eq!(muted_icon(Some("obs/mic.svg")), "obs/mic-off.svg");
        assert_eq!(muted_icon(None), "obs/mic-off.svg");
    }
}
