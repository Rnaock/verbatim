//! Verbatim 4 : application Tauri.
//!
//! La page ne touche ni au réseau, ni au disque, ni à la clé API : elle appelle
//! les commandes ci-dessous. Enregistrement, file de transcription et
//! bibliothèque vivent ici, en Rust, et survivent à un rechargement de la page.

pub mod audio;
pub mod calendar;
#[cfg(windows)]
pub mod capture_win;
pub mod core;
pub mod library;
pub mod pipeline;
pub mod recorder;
pub mod transcript;
pub mod update;
#[cfg(windows)]
mod wincap;
pub mod vault;

use crate::core::{ApiError, KeyState, KeyStore, Options, Paths, Res, Settings};
use crate::library::{Item, JobInfo, Library, Summary};
use crate::pipeline::Plan;
use crate::recorder::{LiveStatus, Recorder, Role, Source, SystemClock};
use crate::transcript::{Attribution, Transcript};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;
use tauri::{AppHandle, Emitter, Manager, State};
use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogKind};
use tauri_plugin_opener::OpenerExt;

// ---------------------------------------------------------------------------
// Journal : quelques lignes datées (démarrages, périphériques, erreurs, plantages)
// pour comprendre un problème après coup. Jamais de clé ni de texte transcrit.
// ---------------------------------------------------------------------------
static JOURNAL: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

/// Ajoute une ligne au journal (si un journal est ouvert).
pub fn trace(line: &str) {
    let Some(path) = JOURNAL.get() else { return };
    let now = chrono::Local::now().format("%Y-%m-%d %H:%M:%S%.3f");
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        use std::io::Write;
        let _ = write!(f, "[{now}] {line}\r\n");
    }
}

/// Ouvre le journal et y consigne les plantages (panic) avant l'arrêt du programme.
pub fn open_journal(path: PathBuf) {
    if std::fs::metadata(&path).map(|m| m.len() > 1_000_000).unwrap_or(false) {
        let _ = std::fs::rename(&path, path.with_extension("ancien.txt"));
    }
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = JOURNAL.set(path);
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        trace(&format!("PLANTAGE : {info}"));
        previous(info);
    }));
}

const RETRY_DELAYS: [u64; 3] = [5, 15, 45];

/// Témoin de session : créé au lancement, retiré à la fermeture normale. S'il
/// est encore là au lancement suivant, la session précédente a été interrompue
/// (plantage, programme tué, PC éteint).
const SESSION_MARK: &str = "session.txt";
const START_LINE: &str = "démarrage de Verbatim";

#[derive(Clone, Debug, PartialEq)]
pub struct Crash {
    pub version: String,
    pub panicked: bool,
    pub tail: Vec<String>,
}

/// Fin du journal de la session précédente : les 40 lignes qui précèdent le
/// dernier démarrage (celui de la session en cours).
pub fn crash_report(version: &str, journal: &str) -> Crash {
    let lines: Vec<&str> = journal.lines().collect();
    let end = lines.iter().rposition(|l| l.contains(START_LINE)).unwrap_or(lines.len());
    let tail: Vec<String> = lines[end.saturating_sub(40)..end].iter().map(|l| l.to_string()).collect();
    // Le plantage compte s'il appartient à cette session-là, pas à une plus ancienne.
    let session = tail.iter().rposition(|l| l.contains(START_LINE)).unwrap_or(0);
    let panicked = tail[session..].iter().any(|l| l.contains("PLANTAGE"));
    Crash { version: version.to_string(), panicked, tail }
}

/// Une adresse de contact sûre à placer dans un lien `mailto:`.
fn valid_contact(c: &str) -> bool {
    let ok = |s: &str| !s.is_empty() && s.chars().all(|ch| ch.is_ascii_alphanumeric() || "._-+".contains(ch));
    matches!(c.split_once('@'), Some((user, host)) if ok(user) && ok(host) && host.contains('.'))
}

/// Au lancement : relève un arrêt brutal de la session précédente, puis pose
/// le témoin de la session en cours.
fn begin_session(st: &App) {
    let mark = st.paths.data_dir.join(SESSION_MARK);
    if let Ok(previous) = std::fs::read_to_string(&mark) {
        let version = previous.lines().next().unwrap_or("").trim().to_string();
        let journal = std::fs::read_to_string(st.paths.data_dir.join("journal.txt")).unwrap_or_default();
        let c = crash_report(if version.is_empty() { "?" } else { &version }, &journal);
        trace(&format!("session précédente ({}) interrompue{}", c.version, if c.panicked { ", plantage consigné" } else { "" }));
        *st.crash.lock().unwrap() = Some(c);
    }
    let _ = std::fs::write(&mark, core::VERSION);
}

fn end_session(st: &App) {
    let _ = std::fs::remove_file(st.paths.data_dir.join(SESSION_MARK));
}

struct ActiveRec {
    id: String,
    recorder: Recorder,
    ticker_stop: Arc<AtomicBool>,
}

pub struct App {
    pub paths: Paths,
    pub api: String,
    pub http: reqwest::Client,
    pub keys: Mutex<KeyStore>,
    settings_lock: Mutex<()>,
    lib: RwLock<Arc<Library>>,
    clock: Arc<SystemClock>,
    rec: Mutex<Option<ActiveRec>>,
    jobs: Mutex<HashMap<String, tauri::async_runtime::JoinHandle<()>>>,
    items_sem: Arc<tokio::sync::Semaphore>,
    requests_sem: Arc<tokio::sync::Semaphore>,
    /// Finalisations et imports en cours (fermeture et changement de dossier).
    busy: Arc<std::sync::atomic::AtomicUsize>,
    /// Dernière version trouvée sur GitHub.
    update: Mutex<Option<update::UpdateInfo>>,
    /// Session précédente arrêtée brutalement : version et fin de son journal.
    crash: Mutex<Option<Crash>>,
    /// Adresse iCal secrète (déchiffrée en mémoire seulement).
    cal_url: Mutex<Option<String>>,
    /// Agenda lu : instant de lecture et événements.
    /// Dernière lecture réussie de l'agenda : instant, heure (Unix) et événements.
    cal_cache: Mutex<Option<(std::time::Instant, i64, Arc<Vec<calendar::VEvent>>)>>,
    /// La dernière lecture a échoué (pour ne consigner que le changement d'état).
    cal_failing: AtomicBool,
}

/// Compte une opération longue tant qu'elle vit.
struct BusyGuard(Arc<std::sync::atomic::AtomicUsize>);
impl BusyGuard {
    fn new(c: &Arc<std::sync::atomic::AtomicUsize>) -> Self {
        c.fetch_add(1, Ordering::SeqCst);
        BusyGuard(c.clone())
    }
}
impl Drop for BusyGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

type St<'a> = State<'a, Arc<App>>;

impl App {
    fn lib(&self) -> Arc<Library> {
        self.lib.read().unwrap().clone()
    }
    fn settings(&self) -> Settings {
        core::load_settings(&self.paths)
    }
    fn key(&self) -> Option<String> {
        self.keys.lock().unwrap().key().map(String::from)
    }
}

fn api_base() -> String {
    // Redirection vers une fausse API pour les tests : build de développement seulement.
    #[cfg(debug_assertions)]
    if let Ok(v) = std::env::var("VERBATIM_API_BASE") {
        return v;
    }
    core::DEFAULT_API.to_string()
}

fn err<E: std::fmt::Display>(e: E) -> ApiError {
    ApiError::new(500, e.to_string())
}

fn emit_item(app: &AppHandle, lib: &Library, id: &str) {
    if let Ok(item) = lib.load(id) {
        let _ = app.emit("item", lib.summary(&item));
    } else {
        let _ = app.emit("item-removed", id);
    }
}

fn emit_job(app: &AppHandle, id: &str, job: Option<JobInfo>) {
    let _ = app.emit("job", json!({ "id": id, "job": job }));
}

fn emit_progress(app: &AppHandle, id: &str, stage: &str, p: f32) {
    let _ = app.emit("progress", json!({ "id": id, "stage": stage, "progress": p }));
}

// ---------------------------------------------------------------------------
// État, clé, réglages
// ---------------------------------------------------------------------------
#[derive(Serialize)]
struct AppState {
    version: &'static str,
    key: KeyState,
    settings: Settings,
    library: String,
    recording: Option<String>,
    windows: bool,
    simulated_audio: bool,
    jobs: Vec<String>,
    updates: bool,
    repo: Option<String>,
    /// Adresse des rapports de plantage (aucune : rapport par GitHub seulement).
    contact: Option<&'static str>,
    /// Version de la session précédente si elle s'est arrêtée brutalement.
    crash: Option<String>,
    /// Version précédente réinstallable (« précédente » si son numéro est inconnu).
    rollback: Option<String>,
}

fn simulated_audio() -> bool {
    !cfg!(windows) || (cfg!(debug_assertions) && std::env::var("VERBATIM_FAKE_AUDIO").is_ok())
}

#[tauri::command]
fn app_state(st: St<'_>) -> AppState {
    AppState {
        version: core::VERSION,
        key: st.keys.lock().unwrap().state(),
        settings: st.settings(),
        library: st.lib().root.to_string_lossy().into_owned(),
        recording: st.rec.lock().unwrap().as_ref().map(|r| r.id.clone()),
        windows: cfg!(windows),
        simulated_audio: simulated_audio(),
        jobs: st.jobs.lock().unwrap().keys().cloned().collect(),
        updates: update::REPO.is_some(),
        repo: update::REPO.map(String::from),
        contact: core::CONTACT.filter(|c| valid_contact(c)),
        crash: st.crash.lock().unwrap().as_ref().map(|c| c.version.clone()),
        rollback: update::previous_exe().map(|_| {
            let v = st.settings().previous_version;
            if v.is_empty() { "précédente".into() } else { v }
        }),
    }
}

#[tauri::command]
fn key_set(st: St<'_>, key: Option<String>, remember: Option<bool>) -> Res<KeyState> {
    st.keys.lock().unwrap().update(&st.paths, key, remember)
}

#[tauri::command]
fn key_clear(st: St<'_>) -> Res<KeyState> {
    st.keys.lock().unwrap().clear(&st.paths)
}

#[tauri::command]
fn settings_set(app: AppHandle, st: St<'_>, patch: Value) -> Res<Settings> {
    let _g = st.settings_lock.lock().unwrap();
    if patch.get("library_dir").is_some()
        && (st.rec.lock().unwrap().is_some() || !st.jobs.lock().unwrap().is_empty() || st.busy.load(Ordering::SeqCst) > 0)
    {
        return Err(ApiError::new(409, "termine d'abord l'enregistrement, l'import ou la transcription en cours"));
    }
    let before = st.settings();
    let s = core::save_settings(&st.paths, &patch)?;
    if st.paths.library(&s) != st.paths.library(&before) {
        let lib = Arc::new(Library::open(&st.paths.library(&s))?);
        let _ = app.asset_protocol_scope().allow_directory(&lib.root, true);
        let _ = lib.migrate_legacy(&s.my_name);
        *st.lib.write().unwrap() = lib;
        let _ = app.emit("library-reset", ());
    }
    Ok(s)
}

#[tauri::command]
async fn balance(st: St<'_>) -> Res<core::Balance> {
    let key = st.key().ok_or(ApiError::new(400, "aucune clé"))?;
    core::balance(&st.http, &st.api, &key).await
}

// ---------------------------------------------------------------------------
// Périphériques et enregistrement
// ---------------------------------------------------------------------------
#[derive(Serialize, Default)]
struct DevicesOut {
    inputs: Vec<(String, String, bool)>,
    outputs: Vec<(String, String, bool)>,
}

#[tauri::command]
async fn devices() -> DevicesOut {
    if simulated_audio() {
        return DevicesOut {
            inputs: vec![("sim-mic".into(), "Micro simulé".into(), true)],
            outputs: vec![("sim-out".into(), "Haut-parleurs simulés".into(), true)],
        };
    }
    #[cfg(windows)]
    {
        let d = tauri::async_runtime::spawn_blocking(capture_win::list_devices).await.unwrap_or_default();
        return DevicesOut {
            inputs: d.inputs.into_iter().map(|x| (x.id, x.name, x.default)).collect(),
            outputs: d.outputs.into_iter().map(|x| (x.id, x.name, x.default)).collect(),
        };
    }
    #[allow(unreachable_code)]
    DevicesOut::default()
}

fn build_source(st: &App, role: Role, s: &Settings) -> Box<dyn Source> {
    if simulated_audio() {
        return Box::new(recorder::SynthSource {
            clock: st.clock.clone(),
            device: if role == Role::Mic { "Micro simulé".into() } else { "Tout le son du PC (simulé)".into() },
            rate: if role == Role::Mic { 48_000 } else { 44_100 },
            amp: 0.25,
            seed: if role == Role::Mic { 11 } else { 23 },
            script: if role == Role::Mic { |t| (t % 6.0) < 3.0 } else { |t| (t % 6.0) >= 3.0 },
            silent_gaps: role == Role::Pc,
            switch_after: None,
        });
    }
    #[cfg(windows)]
    {
        use capture_win::{Target, WasapiSource};
        let target = match role {
            Role::Mic if s.mic_device == "default" => Target::Default,
            Role::Mic => Target::Device(s.mic_device.clone(), s.mic_device_name.clone()),
            Role::Pc if s.pc_device == "all" => Target::AllAudio,
            Role::Pc if s.pc_device == "default" => Target::Default,
            Role::Pc => Target::Device(s.pc_device.clone(), s.pc_device_name.clone()),
        };
        return Box::new(WasapiSource { role, target, clock: st.clock.clone() });
    }
    #[allow(unreachable_code)]
    {
        let _ = s;
        unreachable!()
    }
}

/// Empêche la mise en veille tant que le fil qui l'appelle vit.
fn keep_awake(on: bool) {
    #[cfg(windows)]
    unsafe {
        use windows::Win32::System::Power::{SetThreadExecutionState, ES_CONTINUOUS, ES_SYSTEM_REQUIRED};
        SetThreadExecutionState(if on { ES_CONTINUOUS | ES_SYSTEM_REQUIRED } else { ES_CONTINUOUS });
    }
    #[cfg(not(windows))]
    let _ = on;
}

#[tauri::command]
fn rec_start(app: AppHandle, st: St<'_>, mic: bool, pc: bool, title: Option<String>, event: Option<String>) -> Res<String> {
    if !mic && !pc {
        return Err(ApiError::new(400, "choisis au moins une source"));
    }
    let mut guard = st.rec.lock().unwrap();
    if guard.is_some() {
        return Err(ApiError::new(409, "un enregistrement est déjà en cours"));
    }
    let _ = core::save_settings(&st.paths, &json!({ "rec_mic": mic, "rec_pc": pc }));
    let s = st.settings();
    let lib = st.lib();
    let mut roles = vec![];
    if mic {
        roles.push(Role::Mic);
    }
    if pc {
        roles.push(Role::Pc);
    }
    let ev = pick_event(&st, event.as_deref());
    let title = title
        .filter(|t| !t.trim().is_empty())
        .or_else(|| ev.as_ref().map(|e| e.title.clone()))
        .unwrap_or_else(|| "Enregistrement".into());
    let item = lib.create(&title, library::Kind::Recording, library::State::Recording)?;
    lib.update(&item.id, |i| {
        i.roles = roles.clone();
        i.event = ev.clone();
    })?;
    let sources: Vec<(Role, Box<dyn Source>)> = roles.iter().map(|&r| (r, build_source(&st, r, &s))).collect();
    let recorder = match Recorder::start(&lib.dir(&item.id)?, st.clock.clone(), sources) {
        Ok(r) => r,
        Err(e) => {
            let _ = lib.update(&item.id, |i| {
                i.state = library::State::Failed;
                i.error = Some(format!("Démarrage impossible : {e}"));
            });
            return Err(err(e));
        }
    };
    let ticker_stop = Arc::new(AtomicBool::new(false));
    trace(&format!(
        "enregistrement {} : micro={mic} pc={pc} (micro {:?}, PC {:?}), rendez-vous {}",
        short_id(&item.id),
        s.mic_device,
        s.pc_device,
        match (&ev, event.as_deref()) {
            (Some(e), Some(_)) => format!("choisi ({} participants)", e.people.len()),
            (Some(e), None) => format!("lié automatiquement ({} participants)", e.people.len()),
            (None, _) => "aucun".into(),
        }
    ));
    *guard = Some(ActiveRec { id: item.id.clone(), recorder, ticker_stop: ticker_stop.clone() });
    drop(guard);
    emit_item(&app, &lib, &item.id);

    // Fil de suivi : vumètres, noms des périphériques, arrêt sur erreur disque, anti-veille.
    let st2 = st.inner().clone();
    let id = item.id.clone();
    std::thread::spawn(move || {
        keep_awake(true);
        let mut devices: HashMap<String, String> = HashMap::new();
        let mut last_status: HashMap<String, String> = HashMap::new();
        let mut n = 0u64;
        // Dernier instant (temps d'enregistrement) où une source a porté du son :
        // sert à prévenir quand on a oublié d'arrêter.
        let mut watch = QuietWatch::default();
        while !ticker_stop.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(100));
            let live: Option<LiveStatus> = st2.rec.lock().unwrap().as_ref().filter(|r| r.id == id).map(|r| r.recorder.live());
            let Some(live) = live else { break };
            let (quiet, warn) = watch.update(live.elapsed, live.tracks.iter().any(|t| t.peak_db > QUIET_PEAK_DB));
            if warn {
                trace(&format!("  aucun son depuis {:.0} s (à {:.0} s) : rappel affiché", quiet, live.elapsed));
                if let Some(w) = app.get_webview_window("main") {
                    let _ = w.request_user_attention(Some(tauri::UserAttentionType::Informational));
                }
            }
            if ticker_stop.load(Ordering::SeqCst) {
                break;
            }
            let _ = app.emit("rec-live", json!({ "id": id, "live": live, "quiet": quiet }));
            n += 1;
            let mut changed = false;
            for t in &live.tracks {
                let st_line = format!(
                    "{:?}{}{}",
                    t.status.state,
                    t.status.device.as_ref().map(|d| format!(" [{d}]")).unwrap_or_default(),
                    t.status.message.as_ref().map(|m| format!(" ({m})")).unwrap_or_default()
                );
                if last_status.insert(t.role.stem().to_string(), st_line.clone()).as_deref() != Some(st_line.as_str()) {
                    trace(&format!("  {} à {:.1} s : {st_line}", t.role.label(), live.elapsed));
                }
                if let Some(d) = &t.status.device {
                    if devices.insert(t.role.stem().to_string(), d.clone()).as_deref() != Some(d.as_str()) {
                        changed = true;
                    }
                }
            }
            if changed || n % 50 == 0 {
                let devs = devices.clone();
                let el = live.elapsed;
                let _ = st2.lib().update(&id, |i| {
                    i.devices.extend(devs.into_iter());
                    i.duration = Some(el);
                });
            }
            // Garde-fou : un WAV ne peut dépasser ~24 h ; au-delà de 20 h on
            // arrête proprement (ElevenLabs n'accepte de toute façon que 10 h).
            if live.elapsed > 20.0 * 3600.0 {
                trace("arrêt automatique après 20 h");
                let _ = app.emit("rec-error", json!({ "id": id, "message": "Enregistrement arrêté automatiquement après 20 heures." }));
                let _ = stop_recording(&app, &st2);
                break;
            }
            if live.tracks.iter().any(|t| t.error.is_some()) {
                let msg = live.tracks.iter().find_map(|t| t.error.clone()).unwrap_or_default();
                trace(&format!("  arrêt sur erreur d'écriture : {msg}"));
                let _ = app.emit("rec-error", json!({ "id": id, "message": msg }));
                let _ = stop_recording(&app, &st2);
                break;
            }
        }
        keep_awake(false);
    });
    Ok(item.id)
}

#[tauri::command]
fn rec_pause(st: St<'_>, paused: bool) -> Res<()> {
    let g = st.rec.lock().unwrap();
    let r = g.as_ref().ok_or(ApiError::new(404, "aucun enregistrement en cours"))?;
    if paused {
        r.recorder.pause()
    } else {
        r.recorder.resume()
    }
    Ok(())
}

/// Crête en dessous de laquelle une source est considérée comme silencieuse.
const QUIET_PEAK_DB: f32 = -35.0;
/// Silence sur toutes les sources au bout duquel Verbatim demande si l'appel est fini.
const QUIET_WARN: f64 = 120.0;

/// Suit le silence commun à toutes les sources pendant un enregistrement.
#[derive(Default)]
struct QuietWatch {
    last_sound: f64,
    warned: bool,
}

impl QuietWatch {
    /// `elapsed` : temps d'enregistrement (n'avance pas en pause). Renvoie la
    /// durée de silence et s'il faut prévenir maintenant (une fois par silence).
    fn update(&mut self, elapsed: f64, sound: bool) -> (f64, bool) {
        if sound || elapsed < self.last_sound {
            self.last_sound = elapsed;
            self.warned = false;
        }
        let quiet = (elapsed - self.last_sound).max(0.0);
        let warn = quiet >= QUIET_WARN && !self.warned;
        self.warned |= warn;
        (quiet, warn)
    }
}

fn stop_recording(app: &AppHandle, st: &Arc<App>) -> Res<String> {
    let active = st.rec.lock().unwrap().take().ok_or(ApiError::new(404, "aucun enregistrement en cours"))?;
    active.ticker_stop.store(true, Ordering::SeqCst);
    let id = active.id.clone();
    let lib = st.lib();
    let _ = lib.update(&id, |i| i.state = library::State::Finalizing);
    emit_item(app, &lib, &id);
    let (app2, st2, id2) = (app.clone(), st.clone(), id.clone());
    std::thread::spawn(move || {
        let lib = st2.lib();
        let stopped = active.recorder.stop();
        if let Err(e) = &stopped {
            let _ = lib.update(&id2, |i| i.error = Some(format!("Arrêt incomplet : {e}")));
        }
        trace(&format!(
            "arrêt {} : {}",
            short_id(&id2),
            match &stopped {
                Ok(s) => format!("{:.1} s, pistes en direct {}, écoute en direct {}", s.duration, s.streamed.tracks.iter().all(|t| t.flac_ok), s.streamed.mix_seconds.is_some()),
                Err(e) => format!("ÉCHEC {e}"),
            }
        ));
        let _busy = BusyGuard::new(&st2.busy);
        let t0 = std::time::Instant::now();
        let res = pipeline::finalize_item_with(&lib, &id2, stopped.is_err(), stopped.as_ref().ok().map(|s| &s.streamed), |p| emit_progress(&app2, &id2, "finalize", p));
        trace(&format!("finalisation {} en {:.1} s : {}", short_id(&id2), t0.elapsed().as_secs_f64(), match &res { Ok(it) => describe_tracks(it), Err(e) => format!("ÉCHEC {e}") }));
        emit_item(&app2, &lib, &id2);
        if res.is_ok() {
            let s = st2.settings();
            if s.auto_transcribe && st2.key().is_some() {
                enqueue(&app2, &st2, &id2, Options::from_settings(&s), s.mode.clone());
            }
        }
    });
    Ok(id)
}

#[tauri::command]
fn rec_stop(app: AppHandle, st: St<'_>) -> Res<String> {
    stop_recording(&app, st.inner())
}

// ---------------------------------------------------------------------------
// Bibliothèque
// ---------------------------------------------------------------------------
#[tauri::command]
async fn library_list(st: St<'_>) -> Res<Vec<Summary>> {
    let lib = st.lib();
    tauri::async_runtime::spawn_blocking(move || lib.list()).await.map_err(err)
}

#[tauri::command]
async fn library_search(st: St<'_>, query: String) -> Res<Vec<String>> {
    let lib = st.lib();
    tauri::async_runtime::spawn_blocking(move || lib.search(&query)).await.map_err(err)
}

#[derive(Serialize)]
struct Detail {
    item: Item,
    summary: Summary,
    transcript: Option<Transcript>,
    envelopes: Option<library::Envelopes>,
    playback: Option<String>,
    plan: Option<Plan>,
}

#[tauri::command]
async fn item_get(app: AppHandle, st: St<'_>, id: String) -> Res<Detail> {
    let lib = st.lib();
    let mode = st.settings().mode;
    tauri::async_runtime::spawn_blocking(move || {
        let item = lib.load(&id)?;
        let playback = library::playback_path(&lib, &item);
        if let Some(p) = &playback {
            if !p.starts_with(&lib.root) {
                let _ = app.asset_protocol_scope().allow_file(p);
            }
        }
        Ok(Detail {
            summary: lib.summary(&item),
            transcript: lib.current_transcript(&item),
            envelopes: lib.envelopes(&id),
            playback: playback.map(|p| p.to_string_lossy().into_owned()),
            plan: pipeline::plan(&item, &mode).ok(),
            item,
        })
    })
    .await
    .map_err(err)?
}

#[tauri::command]
fn item_rename(app: AppHandle, st: St<'_>, id: String, title: String) -> Res<()> {
    let t: String = title.trim().chars().filter(|c| !c.is_control()).take(120).collect();
    if t.is_empty() {
        return Err(ApiError::new(400, "titre vide"));
    }
    let lib = st.lib();
    let item = lib.update(&id, |i| i.title = t)?;
    if let (Some(rel), Some(tr)) = (item.current.clone(), lib.current_transcript(&item)) {
        let _ = lib.save_transcript(&item, &rel, &tr);
    }
    emit_item(&app, &lib, &id);
    Ok(())
}

#[tauri::command]
fn item_trash(app: AppHandle, st: St<'_>, id: String) -> Res<()> {
    if st.rec.lock().unwrap().as_ref().map(|r| r.id == id).unwrap_or(false) {
        return Err(ApiError::new(409, "enregistrement en cours"));
    }
    if st.jobs.lock().unwrap().contains_key(&id) {
        return Err(ApiError::new(409, "transcription en cours"));
    }
    let lib = st.lib();
    lib.trash(&id)?;
    let _ = app.emit("item-removed", &id);
    Ok(())
}

fn open_path(p: &Path) -> Res<()> {
    #[cfg(windows)]
    std::process::Command::new("explorer").arg(p).spawn().map_err(err)?;
    #[cfg(not(windows))]
    let _ = std::process::Command::new("xdg-open").arg(p).spawn();
    Ok(())
}

#[tauri::command]
fn open_folder(st: St<'_>, id: Option<String>) -> Res<()> {
    let lib = st.lib();
    match id {
        Some(id) => open_path(&lib.dir(&id)?),
        None => open_path(&lib.root),
    }
}

/// Ouvre la corbeille (conversations supprimées) dans l'explorateur de fichiers.
#[tauri::command]
fn open_trash(st: St<'_>) -> Res<()> {
    let dir = st.lib().root.join(library::TRASH);
    std::fs::create_dir_all(&dir).map_err(err)?;
    open_path(&dir)
}

#[tauri::command]
fn open_url(app: AppHandle, url: String) -> Res<()> {
    let ideas = update::REPO.map(|r| format!("https://github.com/{r}/issues/new?")).filter(|p| url.starts_with(p.as_str())).is_some();
    // Rapport de plantage : uniquement vers l'adresse fixée à la compilation.
    let mail = core::CONTACT.filter(|c| valid_contact(c)).map(|c| format!("mailto:{c}?")).filter(|p| url.starts_with(p.as_str())).is_some();
    let allowed = url.starts_with("https://elevenlabs.io/") || calendar::is_meeting_url(&url) || ideas || mail;
    if !allowed || url.chars().any(|c| c.is_whitespace() || c == '"') {
        return Err(ApiError::new(400, "adresse refusée"));
    }
    app.opener().open_url(url, None::<&str>).map_err(err)
}

// ---------------------------------------------------------------------------
// Import
// ---------------------------------------------------------------------------
#[tauri::command]
async fn pick_files(app: AppHandle) -> Res<Vec<String>> {
    let mut exts: Vec<&str> = pipeline::AUDIO.to_vec();
    exts.extend_from_slice(pipeline::VIDEO);
    let picked = tauri::async_runtime::spawn_blocking(move || {
        app.dialog()
            .file()
            .set_title("Importer des enregistrements")
            .add_filter("Audio ou vidéo", &exts)
            .set_directory(dirs::download_dir().unwrap_or_else(|| PathBuf::from(".")))
            .blocking_pick_files()
    })
    .await
    .map_err(err)?;
    Ok(picked.unwrap_or_default().into_iter().filter_map(|f| f.into_path().ok()).map(|p| p.to_string_lossy().into_owned()).collect())
}

// ---------------------------------------------------------------------------
// Agenda
// ---------------------------------------------------------------------------
/// Âge au-delà duquel l'agenda est relu (l'interface demande une lecture par
/// minute, et une copie plus fraîche encore au retour sur la fenêtre).
const CAL_REFRESH: Duration = Duration::from_secs(2 * 60);

#[tauri::command]
fn calendar_state(st: St<'_>) -> calendar::CalState {
    calendar::state(st.cal_url.lock().unwrap().as_deref())
}

struct CalRead {
    events: Arc<Vec<calendar::VEvent>>,
    /// Heure (Unix) de la lecture dont viennent ces événements.
    read_at: i64,
    /// La relecture vient d'échouer : les événements datent de `read_at`.
    stale: Option<String>,
}

/// Lit l'agenda si la copie est plus vieille que `max_age`. Si la lecture
/// échoue, la dernière copie reste utilisable et l'échec est signalé.
async fn calendar_events(st: &App, max_age: Duration) -> Res<CalRead> {
    let url = st.cal_url.lock().unwrap().clone().ok_or(ApiError::new(404, "aucun agenda connecté"))?;
    if let Some((at, read_at, ev)) = st.cal_cache.lock().unwrap().as_ref() {
        if at.elapsed() < max_age {
            return Ok(CalRead { events: ev.clone(), read_at: *read_at, stale: None });
        }
    }
    match calendar::fetch(&st.http, &url).await {
        Ok(text) => {
            let ev = Arc::new(calendar::parse(&text));
            let read_at = chrono::Utc::now().timestamp();
            *st.cal_cache.lock().unwrap() = Some((std::time::Instant::now(), read_at, ev.clone()));
            if st.cal_failing.swap(false, Ordering::SeqCst) {
                trace("agenda : lecture rétablie");
            }
            Ok(CalRead { events: ev, read_at, stale: None })
        }
        Err(e) => {
            if !st.cal_failing.swap(true, Ordering::SeqCst) {
                trace(&format!("agenda : lecture impossible ({})", e.status));
            }
            match st.cal_cache.lock().unwrap().as_ref() {
                Some((_, read_at, ev)) => Ok(CalRead { events: ev.clone(), read_at: *read_at, stale: Some(e.message) }),
                None => Err(e),
            }
        }
    }
}

/// Ta propre adresse s'affiche avec ton prénom (réglage « Toi »).
fn with_my_name(mut list: Vec<calendar::CalEvent>, my_name: &str) -> Vec<calendar::CalEvent> {
    for e in &mut list {
        for p in e.people.iter_mut().filter(|p| p.me) {
            p.name = my_name.to_string();
            p.guessed = false;
        }
    }
    list
}

fn me_of(st: &App) -> Option<String> {
    st.cal_url.lock().unwrap().as_deref().and_then(calendar::account_of)
}

#[tauri::command]
async fn calendar_set(st: St<'_>, url: Option<String>) -> Res<calendar::CalState> {
    match url.filter(|u| !u.trim().is_empty()) {
        None => {
            calendar::save_url(&st.paths, None)?;
            *st.cal_url.lock().unwrap() = None;
            *st.cal_cache.lock().unwrap() = None;
        }
        Some(u) => {
            let u = calendar::validate_url(&u, cfg!(debug_assertions)).map_err(|e| ApiError::new(400, e))?;
            // On vérifie que l'adresse répond avant de l'enregistrer.
            let text = calendar::fetch(&st.http, &u).await?;
            calendar::save_url(&st.paths, Some(&u))?;
            *st.cal_url.lock().unwrap() = Some(u);
            *st.cal_cache.lock().unwrap() = Some((std::time::Instant::now(), chrono::Utc::now().timestamp(), Arc::new(calendar::parse(&text))));
            trace("agenda connecté");
        }
    }
    Ok(calendar::state(st.cal_url.lock().unwrap().as_deref()))
}

#[derive(Serialize)]
struct CalNow {
    connected: bool,
    /// En cours ou dans les 10 minutes.
    now: Vec<calendar::CalEvent>,
    /// Prochain rendez-vous de la journée, au-delà.
    next: Option<calendar::CalEvent>,
    /// Toute la journée (accueil).
    today: Vec<calendar::CalEvent>,
    /// Heure (Unix) de la lecture de l'agenda dont viennent ces rendez-vous.
    read_at: Option<i64>,
    error: Option<String>,
}

#[tauri::command]
async fn calendar_now(st: St<'_>, force: Option<bool>, max_age: Option<u64>) -> Res<CalNow> {
    if st.cal_url.lock().unwrap().is_none() {
        return Ok(CalNow { connected: false, now: vec![], next: None, today: vec![], read_at: None, error: None });
    }
    let max_age = if force.unwrap_or(false) { Duration::ZERO } else { max_age.map(Duration::from_secs).unwrap_or(CAL_REFRESH).min(CAL_REFRESH) };
    let read = match calendar_events(&st, max_age).await {
        Ok(r) => r,
        Err(e) => return Ok(CalNow { connected: true, now: vec![], next: None, today: vec![], read_at: None, error: Some(e.message) }),
    };
    let (ev, read_at, stale) = (read.events, read.read_at, read.stale);
    let now = chrono::Utc::now();
    let end_of_day = chrono::Local::now().date_naive().and_hms_opt(23, 59, 59).and_then(|d| d.and_local_timezone(chrono::Local).earliest()).map(|d| d.with_timezone(&chrono::Utc)).unwrap_or(now + chrono::Duration::hours(12));
    let people = st.settings().people;
    let start_of_day = chrono::Local::now().date_naive().and_hms_opt(0, 0, 0).and_then(|d| d.and_local_timezone(chrono::Local).earliest()).map(|d| d.with_timezone(&chrono::Utc)).unwrap_or(now - chrono::Duration::hours(12));
    let today = with_my_name(calendar::events_between(&ev, start_of_day, end_of_day.max(now + chrono::Duration::hours(1)), me_of(&st).as_deref(), &people), &st.settings().my_name);
    let current = calendar::current(&today, now);
    let next = today.iter().find(|e| e.start > now.timestamp() + calendar::LEAD_MIN * 60).cloned();
    Ok(CalNow { connected: true, now: current, next, today, read_at: Some(read_at), error: stale })
}

/// Rendez-vous proches d'un instant (pour lier une conversation après coup).
#[tauri::command]
async fn calendar_around(st: St<'_>, ts: i64) -> Res<Vec<calendar::CalEvent>> {
    let ev = calendar_events(&st, CAL_REFRESH).await?.events;
    let at = chrono::DateTime::from_timestamp(ts, 0).unwrap_or_else(chrono::Utc::now);
    let people = st.settings().people;
    Ok(with_my_name(calendar::events_between(&ev, at - chrono::Duration::hours(2), at + chrono::Duration::hours(2), me_of(&st).as_deref(), &people), &st.settings().my_name))
}

/// Événement à associer à un nouvel enregistrement : celui demandé, sinon
/// l'unique rendez-vous en cours (s'il y en a plusieurs, on ne devine pas).
/// Utilise la dernière lecture de l'agenda : démarrer ne doit jamais attendre le réseau.
fn pick_event(st: &App, wanted: Option<&str>) -> Option<calendar::CalEvent> {
    if wanted == Some("") || st.cal_url.lock().unwrap().is_none() {
        return None;
    }
    let ev = st.cal_cache.lock().unwrap().as_ref().map(|(_, _, e)| e.clone())?;
    let now = chrono::Utc::now();
    let people = st.settings().people;
    let list = with_my_name(calendar::events_between(&ev, now - chrono::Duration::hours(3), now + chrono::Duration::hours(3), me_of(st).as_deref(), &people), &st.settings().my_name);
    match wanted {
        Some(uid) => list.into_iter().find(|e| e.uid == uid),
        None => {
            let cur = calendar::current(&list, now);
            (cur.len() == 1).then(|| cur.into_iter().next()).flatten()
        }
    }
}

#[tauri::command]
async fn item_link_event(app: AppHandle, st: St<'_>, id: String, event: Option<calendar::CalEvent>) -> Res<()> {
    let lib = st.lib();
    let item = lib.load(&id)?;
    let default_title = item.event.as_ref().map(|e| e.title == item.title).unwrap_or(false) || item.title.starts_with("Enregistrement");
    trace(&format!("rendez-vous {} : {}", short_id(&id), if event.is_some() { "lié à la main" } else { "délié" }));
    let item = lib.update(&id, |i| {
        if let (Some(e), true) = (&event, default_title) {
            i.title = e.title.clone();
        }
        i.event = event.clone();
    })?;
    // Noms des participants proposés tout de suite, sans repayer.
    if let (Some(rel), Some(mut t), Some(ev)) = (item.current.clone(), lib.current_transcript(&item), item.event.clone()) {
        let before = t.speakers.clone();
        pipeline::name_from_event(&mut t, &ev, &st.settings().my_name);
        if t.speakers != before {
            lib.save_transcript(&item, &rel, &t)?;
        }
    }
    emit_item(&app, &lib, &id);
    Ok(())
}

/// Corrige le nom d'une personne : annuaire, rendez-vous de la conversation, et
/// locuteur qui portait l'ancien nom.
#[tauri::command]
fn person_rename(app: AppHandle, st: St<'_>, id: Option<String>, email: String, name: String) -> Res<()> {
    let email = email.trim().to_lowercase();
    let name: String = name.trim().chars().filter(|c| !c.is_control()).take(40).collect();
    if !email.contains('@') {
        return Err(ApiError::new(400, "adresse invalide"));
    }
    {
        let _g = st.settings_lock.lock().unwrap();
        let mut people = st.settings().people;
        if name.is_empty() {
            people.remove(&email);
        } else {
            people.insert(email.clone(), name.clone());
        }
        core::save_settings(&st.paths, &json!({ "people": people }))?;
    }
    trace(&format!("annuaire : nom {}{}", if name.is_empty() { "oublié" } else { "corrigé" }, id.as_deref().map(|i| format!(" (conversation {})", short_id(i))).unwrap_or_default()));
    let Some(id) = id else { return Ok(()) };
    if name.is_empty() {
        return Ok(());
    }
    let lib = st.lib();
    let mut old = None;
    let item = lib.update(&id, |i| {
        if let Some(ev) = i.event.as_mut() {
            for p in ev.people.iter_mut().filter(|p| p.email == email) {
                old = Some(std::mem::replace(&mut p.name, name.clone()));
                p.guessed = false;
            }
        }
    })?;
    if let (Some(old), Some(rel), Some(mut t)) = (old, item.current.clone(), lib.current_transcript(&item)) {
        let mut changed = false;
        for s in t.speakers.iter_mut().filter(|s| s.name == old) {
            s.name = name.clone();
            changed = true;
        }
        if changed {
            lib.save_transcript(&item, &rel, &t)?;
        }
    }
    emit_item(&app, &lib, &id);
    Ok(())
}

// ---------------------------------------------------------------------------
// Mises à jour
// ---------------------------------------------------------------------------
fn ensure_idle(st: &App) -> Res<()> {
    if st.rec.lock().unwrap().is_some() || !st.jobs.lock().unwrap().is_empty() || st.busy.load(Ordering::SeqCst) > 0 {
        return Err(ApiError::new(409, "termine d'abord l'enregistrement, l'import ou la transcription en cours"));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Signaler un problème : capture de la fenêtre + contexte technique
// ---------------------------------------------------------------------------
#[derive(Serialize)]
struct Capture {
    /// Aperçu (data URL PNG).
    preview: String,
    path: String,
    clipboard: bool,
}

#[tauri::command]
fn bug_capture(app: AppHandle, st: St<'_>) -> Res<Capture> {
    #[cfg(windows)]
    {
        let w = app.get_webview_window("main").ok_or(ApiError::new(500, "fenêtre introuvable"))?;
        let hwnd = w.hwnd().map_err(|e| ApiError::new(500, e.to_string()))?;
        let shot = wincap::capture(windows::Win32::Foundation::HWND(hwnd.0 as _)).map_err(|e| ApiError::new(500, e))?;
        let png = wincap::png(&shot).map_err(|e| ApiError::new(500, e))?;
        let dir = st.paths.data_dir.join("captures");
        std::fs::create_dir_all(&dir)?;
        // On garde les 10 dernières captures.
        if let Ok(rd) = std::fs::read_dir(&dir) {
            let mut old: Vec<PathBuf> = rd.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "png")).collect();
            old.sort();
            for p in old.iter().rev().skip(9) {
                let _ = std::fs::remove_file(p);
            }
        }
        let path = dir.join(format!("capture-{}.png", chrono::Local::now().format("%Y-%m-%d-%Hh%Mm%Ss")));
        std::fs::write(&path, &png)?;
        let clipboard = wincap::to_clipboard(&shot, &png).is_ok();
        trace(&format!("capture pour signalement ({}×{}, presse-papiers {clipboard})", shot.width, shot.height));
        use base64::Engine;
        Ok(Capture { preview: format!("data:image/png;base64,{}", base64::engine::general_purpose::STANDARD.encode(&png)), path: path.to_string_lossy().into_owned(), clipboard })
    }
    #[cfg(not(windows))]
    {
        let _ = (&app, &st);
        Err(ApiError::new(501, "capture d'écran disponible seulement sous Windows"))
    }
}

#[tauri::command]
fn reveal_file(app: AppHandle, st: St<'_>, path: String) -> Res<()> {
    // Seulement les captures de Verbatim.
    let p = PathBuf::from(&path);
    if !p.starts_with(st.paths.data_dir.join("captures")) {
        return Err(ApiError::new(403, "fichier refusé"));
    }
    app.opener().reveal_item_in_dir(&p).map_err(|e| ApiError::new(500, e.to_string()))
}

/// Retire d'une ligne du journal ce qui pourrait identifier une conversation :
/// dossier personnel, et nom des dossiers de la bibliothèque (date gardée).
fn sanitize_line(line: &str, library: &str, home: &str) -> String {
    let mut out = line.to_string();
    if !library.is_empty() {
        let mut res = String::new();
        let mut rest = out.as_str();
        while let Some(i) = rest.find(library) {
            res.push_str(&rest[..i]);
            res.push_str("<bibliothèque>");
            rest = &rest[i + library.len()..];
            if let Some(r) = rest.strip_prefix(['\\', '/']) {
                let end = r.find(['\\', '/']).unwrap_or(r.len());
                let folder: String = r[..end].chars().take(16).collect();
                res.push_str(&format!("\\{folder}…"));
                rest = &r[end..];
            }
        }
        res.push_str(rest);
        out = res;
    }
    if !home.is_empty() {
        out = out.replace(home, "%USERPROFILE%");
    }
    out
}

/// Contexte technique joint à un signalement : version, réglages utiles, fin
/// du journal. Montré en entier à l'utilisateur avant publication.
#[tauri::command]
fn bug_context(st: St<'_>) -> String {
    let journal = std::fs::read_to_string(st.paths.data_dir.join("journal.txt")).unwrap_or_default();
    let tail: Vec<&str> = journal.lines().rev().take(40).collect::<Vec<_>>().into_iter().rev().collect();
    context_text(&st, core::VERSION, &tail)
}

/// Rapport d'un arrêt brutal : version concernée et fin du journal de cette
/// session-là. Montré en entier avant tout envoi.
#[tauri::command]
fn crash_context(st: St<'_>) -> Res<String> {
    let c = st.crash.lock().unwrap().clone().ok_or(ApiError::new(404, "aucun arrêt brutal à signaler"))?;
    let tail: Vec<&str> = c.tail.iter().map(String::as_str).collect();
    Ok(format!("Arrêt brutal de Verbatim{}\n{}", if c.panicked { " (plantage consigné)" } else { "" }, context_text(&st, &c.version, &tail)))
}

/// L'utilisateur a vu la proposition de rapport : ne plus la montrer.
#[tauri::command]
fn crash_dismiss(st: St<'_>) {
    *st.crash.lock().unwrap() = None;
}

fn context_text(st: &App, version: &str, tail: &[&str]) -> String {
    let s = st.settings();
    let lib = st.lib().root.to_string_lossy().into_owned();
    let home = dirs::home_dir().map(|h| h.to_string_lossy().into_owned()).unwrap_or_default();
    let tail: Vec<String> = tail.iter().map(|l| sanitize_line(l, &lib, &home)).collect();
    let mut text = format!(
        "Verbatim {} · {} · sources micro={} pc={} · mode {} · thème {}\n\nJournal (40 dernières lignes) :\n```\n{}\n```",
        version,
        std::env::consts::OS,
        s.rec_mic,
        s.rec_pc,
        s.mode,
        s.theme,
        tail.join("\n")
    );
    if text.len() > 5500 {
        let cut = text.char_indices().map(|(i, _)| i).take_while(|&i| i < 5400).last().unwrap_or(0);
        text.truncate(cut);
        text.push_str("\n…\n```");
    }
    text
}

/// Erreurs de l'interface, pour le journal (texte tronqué, jamais de contenu).
#[tauri::command]
fn log_ui(message: String) {
    let m: String = message.chars().filter(|c| !c.is_control()).take(300).collect();
    trace(&format!("interface : {m}"));
}

#[tauri::command]
fn journal_show(app: AppHandle, st: St<'_>) -> Res<()> {
    let p = st.paths.data_dir.join("journal.txt");
    if !p.exists() {
        return Err(ApiError::new(404, "journal vide pour l'instant"));
    }
    app.opener().reveal_item_in_dir(&p).map_err(|e| ApiError::new(500, e.to_string()))
}

#[tauri::command]
async fn update_check(st: St<'_>) -> Res<Option<update::UpdateInfo>> {
    let found = update::check(&st.http).await;
    trace(&format!("mises à jour : {}", match &found { Ok(Some(u)) => format!("{} disponible", u.version), Ok(None) => "à jour".into(), Err(e) => format!("vérification impossible ({})", e.status) }));
    let found = found?;
    *st.update.lock().unwrap() = found.clone();
    Ok(found)
}

/// Remplace l'exécutable par `candidate` (déjà vérifié), relance et quitte.
fn install_and_restart(app: &AppHandle, st: &App, candidate: &Path) -> Res<()> {
    let version = update::probe(candidate).map_err(|e| ApiError::new(400, e))?;
    ensure_idle(st)?;
    let exe = update::swap(candidate).map_err(|e| ApiError::new(500, e))?;
    trace(&format!("mise à jour vers {version} installée"));
    // La version quittée reste à côté du programme. En cas de retour en
    // arrière, elle n'est plus annoncée comme une nouveauté.
    let mut patch = serde_json::json!({ "previous_version": core::VERSION });
    if !update::is_newer(&version, core::VERSION) {
        patch["skip_version"] = core::VERSION.into();
    }
    {
        let _g = st.settings_lock.lock().unwrap();
        let _ = core::save_settings(&st.paths, &patch);
    }
    update::relaunch(&exe).map_err(|e| ApiError::new(500, format!("{e}. Relance Verbatim à la main : la nouvelle version est en place.")))?;
    app.exit(0);
    Ok(())
}

#[tauri::command]
async fn update_install(app: AppHandle, st: St<'_>) -> Res<()> {
    ensure_idle(&st)?;
    let info = st.update.lock().unwrap().clone().ok_or(ApiError::new(404, "aucune mise à jour à installer"))?;
    let app2 = app.clone();
    let mut last = -1.0f32;
    let path = update::download(&st.http, &st.paths.data_dir, &info, |p| {
        if p - last >= 0.02 || p >= 1.0 {
            last = p;
            let _ = app2.emit("update-progress", p);
        }
    })
    .await?;
    let (app3, st3) = (app.clone(), st.inner().clone());
    tauri::async_runtime::spawn_blocking(move || install_and_restart(&app3, &st3, &path)).await.map_err(err)?
}

/// Réinstalle la version gardée à côté du programme lors de la dernière mise à jour.
#[tauri::command]
async fn update_rollback(app: AppHandle, st: St<'_>) -> Res<()> {
    ensure_idle(&st)?;
    let previous = update::previous_exe().ok_or(ApiError::new(404, "aucune version précédente à côté de Verbatim"))?;
    let (app2, st2) = (app.clone(), st.inner().clone());
    tauri::async_runtime::spawn_blocking(move || {
        // Copie d'abord : le fichier d'origine est remplacé pendant l'échange.
        let candidate = update::stage_file(&st2.paths.data_dir, &previous).map_err(|e| ApiError::new(400, e))?;
        install_and_restart(&app2, &st2, &candidate)
    })
    .await
    .map_err(err)?
}

#[tauri::command]
async fn update_install_file(app: AppHandle, st: St<'_>, path: Option<String>) -> Res<bool> {
    ensure_idle(&st)?;
    let path = match path {
        Some(p) => PathBuf::from(p),
        None => {
            let app2 = app.clone();
            let picked = tauri::async_runtime::spawn_blocking(move || {
                app2.dialog()
                    .file()
                    .set_title("Installer une version de Verbatim")
                    .add_filter("Verbatim (.exe ou .zip)", &["exe", "zip"])
                    .set_directory(dirs::download_dir().unwrap_or_else(|| PathBuf::from(".")))
                    .blocking_pick_file()
            })
            .await
            .map_err(err)?;
            match picked.and_then(|f| f.into_path().ok()) {
                Some(p) => p,
                None => return Ok(false),
            }
        }
    };
    let (app2, st2) = (app.clone(), st.inner().clone());
    tauri::async_runtime::spawn_blocking(move || {
        let candidate = update::stage_file(&st2.paths.data_dir, &path).map_err(|e| ApiError::new(400, e))?;
        install_and_restart(&app2, &st2, &candidate).map(|_| true)
    })
    .await
    .map_err(err)?
}

#[derive(Serialize)]
struct ImportOut {
    ids: Vec<String>,
    rejected: Vec<String>,
}

#[tauri::command]
fn import_paths(app: AppHandle, st: St<'_>, paths: Vec<String>) -> Res<ImportOut> {
    let lib = st.lib();
    let mut out = ImportOut { ids: vec![], rejected: vec![] };
    for p in paths.iter().take(200) {
        let path = PathBuf::from(p);
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| p.clone());
        if !path.is_file() || !pipeline::is_media(&path) || path.starts_with(&lib.root) {
            out.rejected.push(name);
            continue;
        }
        match pipeline::import_create(&lib, &path) {
            Ok(item) => {
                emit_item(&app, &lib, &item.id);
                out.ids.push(item.id.clone());
                let (app2, lib2, id) = (app.clone(), lib.clone(), item.id.clone());
                let st2 = st.inner().clone();
                std::thread::spawn(move || {
                    let _busy = BusyGuard::new(&st2.busy);
                    let res = pipeline::import_fill(&lib2, &id, |p| emit_progress(&app2, &id, "import", p));
                    trace(&format!(
                        "import {} : {}",
                        short_id(&id),
                        match &res {
                            Ok(it) => it.source.as_ref().map(|f| format!(
                                ".{} {:.0} s, {} Mo{}{}",
                                Path::new(&f.name).extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default(),
                                it.duration.unwrap_or(0.0),
                                f.size / 1_000_000,
                                if f.video { ", vidéo" } else { "" },
                                if f.decodable { "" } else { ", illisible par Verbatim (envoyé tel quel)" }
                            )).unwrap_or_else(|| "ok".into()),
                            Err(e) => format!("ÉCHEC {e}"),
                        }
                    ));
                    emit_item(&app2, &lib2, &id);
                    let s = st2.settings();
                    if res.is_ok() && s.auto_transcribe && st2.key().is_some() {
                        enqueue(&app2, &st2, &id, Options::from_settings(&s), s.mode.clone());
                    }
                });
            }
            Err(_) => out.rejected.push(name),
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Transcription
// ---------------------------------------------------------------------------
#[derive(Deserialize, Clone, Debug)]
struct TranscribeReq {
    lang: String,
    speakers: String,
    no_verbatim: bool,
    #[serde(default)]
    keyterms: Vec<String>,
    mode: String,
}

#[tauri::command]
fn estimate(st: St<'_>, id: String, mode: String) -> Res<Plan> {
    let item = st.lib().load(&id)?;
    pipeline::plan(&item, &mode).map_err(|e| ApiError::new(400, e.to_string()))
}

#[tauri::command]
fn transcribe(app: AppHandle, st: St<'_>, id: String, req: Option<TranscribeReq>) -> Res<()> {
    if st.key().is_none() {
        return Err(ApiError::new(400, "aucune clé API configurée"));
    }
    let s = st.settings();
    let (opts, mode) = match req {
        Some(r) => (Options { lang: r.lang, speakers: r.speakers, no_verbatim: r.no_verbatim, keyterms: r.keyterms }, r.mode),
        None => (Options::from_settings(&s), s.mode.clone()),
    };
    let item = st.lib().load(&id)?;
    pipeline::plan(&item, &mode).map_err(|e| ApiError::new(400, e.to_string()))?;
    if st.jobs.lock().unwrap().contains_key(&id) {
        return Err(ApiError::new(409, "transcription déjà en cours"));
    }
    enqueue(&app, st.inner(), &id, opts, mode);
    Ok(())
}

#[tauri::command]
fn transcribe_cancel(app: AppHandle, st: St<'_>, id: String) -> Res<()> {
    if let Some(h) = st.jobs.lock().unwrap().remove(&id) {
        h.abort();
        trace(&format!("transcription {} : annulée", short_id(&id)));
    }
    let lib = st.lib();
    let _ = lib.update(&id, |i| i.job = None);
    pipeline::clear_cache(&lib, &id);
    emit_job(&app, &id, None);
    emit_item(&app, &lib, &id);
    Ok(())
}

fn enqueue(app: &AppHandle, st: &Arc<App>, id: &str, opts: Options, mode: String) {
    let lib = st.lib();
    if let Ok(item) = pipeline::set_job(&lib, id, "queued", None, None) {
        emit_job(app, id, item.job);
    }
    let (app2, st2, id2) = (app.clone(), st.clone(), id.to_string());
    let handle = tauri::async_runtime::spawn(async move {
        let res = run_job(&app2, &st2, &id2, &opts, &mode).await;
        st2.jobs.lock().unwrap().remove(&id2);
        let lib = st2.lib();
        trace(&format!(
            "transcription {} : {}",
            short_id(&id2),
            match &res {
                Ok(()) => st2.lib().load(&id2).ok().and_then(|i| st2.lib().current_transcript(&i)).map(|t| format!("ok, {} voix, {} paragraphes, mode {:?}", t.speakers.len(), t.segments.len(), t.mode)).unwrap_or_else(|| "ok".into()),
                Err(e) => format!("ÉCHEC {} {}", e.status, e.message),
            }
        ));
        match res {
            Ok(()) => emit_job(&app2, &id2, None),
            Err(e) => {
                let msg = friendly(&e);
                if let Ok(item) = pipeline::set_job(&lib, &id2, "error", Some(msg), None) {
                    emit_job(&app2, &id2, item.job);
                }
            }
        }
        emit_item(&app2, &lib, &id2);
    });
    st.jobs.lock().unwrap().insert(id.to_string(), handle);
}

/// Erreur « plus assez de crédits », d'où qu'elle vienne (refus d'ElevenLabs
/// ou vérification préalable du solde).
fn is_quota(e: &ApiError) -> bool {
    let low = e.message.to_lowercase();
    e.status == 402 || low.contains("quota") || low.contains("credit") || low.contains("crédit")
}

fn friendly(e: &ApiError) -> String {
    let d = e.message.as_str();
    match e.status {
        _ if e.status == 402 => d.to_string(),
        _ if is_quota(e) => format!("Plus assez de crédits ElevenLabs pour cette transcription. L'audio est conservé : recharge ton compte, puis relance. ({d})"),
        0 => format!("Connexion à ElevenLabs impossible. Vérifie ta connexion internet. ({d})"),
        401 => format!("Clé refusée par ElevenLabs. ({d})"),
        422 => format!("Paramètres refusés par ElevenLabs : {d}"),
        429 => format!("ElevenLabs est saturé, réessaie dans un moment. ({d})"),
        _ => d.to_string(),
    }
}

async fn run_job(app: &AppHandle, st: &Arc<App>, id: &str, opts: &Options, mode: &str) -> Res<()> {
    let _permit = st.items_sem.clone().acquire_owned().await.map_err(err)?;
    let key = st.key().ok_or(ApiError::new(400, "aucune clé API configurée"))?;
    let lib = st.lib();
    let set = |state: &str, msg: Option<String>, p: Option<f32>| {
        if let Ok(item) = pipeline::set_job(&lib, id, state, msg, p) {
            emit_job(app, id, item.job);
        }
    };
    set("preparing", None, Some(0.0));
    let item = lib.load(id)?;
    let plan = pipeline::plan(&item, mode).map_err(|e| ApiError::new(400, e.to_string()))?;
    // Solde avant envoi : sert à mesurer le coût réel. Il ne bloque jamais :
    // ElevenLabs décide, et refuse sans rien facturer si le compte est vide.
    let keyterms = opts.keyterms.iter().any(|k| !k.trim().is_empty());
    let before = core::balance(&st.http, &st.api, &key).await.ok();
    absorb_late_charge(&st, before.as_ref());
    let rate = st.settings().learned_rate();
    let estimated = rate.map(|r| core::estimate_credits(plan.billed_seconds(), r, keyterms));
    let eur = api_eur(plan.billed_seconds(), keyterms);
    let alone = st.jobs.lock().unwrap().len() <= 1;
    let left = before.as_ref().and_then(|b| b.remaining());
    trace(&format!(
        "transcription {} : mode {:?}, {} envoi(s), {:.0} s facturées, vocabulaire {}, estimé {} ({:.2} €), solde {}{}",
        short_id(id),
        plan.mode,
        plan.parts.len(),
        plan.billed_seconds(),
        keyterms,
        estimated.map(|e| format!("{e:.0} crédits")).unwrap_or_else(|| "crédits inconnus".into()),
        eur,
        left.map(|r| format!("{r:.0}")).unwrap_or_else(|| "inconnu".into()),
        match (estimated, left) {
            (Some(e), Some(l)) if l < e => " (solde peut-être insuffisant, envoi quand même)",
            _ => "",
        }
    ));

    // 1. Fichiers à envoyer.
    let (lib2, item2, plan2, app2, id2, st2) = (lib.clone(), item.clone(), plan.clone(), app.clone(), id.to_string(), st.clone());
    let files = tauri::async_runtime::spawn_blocking(move || {
        let mut last = -1.0f32;
        pipeline::prepare(&lib2, &item2, &plan2, &mut |p| {
            if p - last >= 0.02 && st2.jobs.lock().unwrap().contains_key(&id2) {
                last = p;
                if let Ok(it) = pipeline::set_job(&lib2, &id2, "preparing", None, Some(p)) {
                    emit_job(&app2, &id2, it.job);
                }
            }
        })
    })
    .await
    .map_err(err)??;

    // 2. Envois, en parallèle, avec relances.
    let sizes: Vec<u64> = files.iter().map(|f| std::fs::metadata(f).map(|m| m.len()).unwrap_or(1)).collect();
    let total: u64 = sizes.iter().sum::<u64>().max(1);
    let sent = Arc::new(Mutex::new(vec![0u64; files.len()]));
    let last_pct = Arc::new(Mutex::new(-1i32));
    set("uploading", None, Some(0.0));
    // JoinSet : si la tâche est annulée ou qu'un envoi échoue, les autres envois
    // sont interrompus aussitôt (pas de facturation inutile, pas d'état fantôme).
    let mut tasks = tokio::task::JoinSet::new();
    for (k, (path, part)) in files.iter().zip(plan.parts.iter()).enumerate() {
        let (st, key, opts, path, part) = (st.clone(), key.clone(), opts.clone(), path.clone(), *part);
        let (sent, last_pct, lib, app, id) = (sent.clone(), last_pct.clone(), lib.clone(), app.clone(), id.to_string());
        let size = sizes[k];
        tasks.spawn(async move {
            let mut attempt = 0;
            loop {
                let _req = st.requests_sem.clone().acquire_owned().await.map_err(err)?;
                let (sent2, last2, lib2, app2, id2, st2) = (sent.clone(), last_pct.clone(), lib.clone(), app.clone(), id.clone(), st.clone());
                let progress = move |s: u64, _t: u64| {
                    if !st2.jobs.lock().unwrap().contains_key(&id2) {
                        return; // annulée entre-temps
                    }
                    let mut v = sent2.lock().unwrap();
                    v[k] = s;
                    let pct = (v.iter().sum::<u64>() * 100 / total) as i32;
                    let mut l = last2.lock().unwrap();
                    if pct != *l {
                        *l = pct;
                        let state = if pct >= 100 { "processing" } else { "uploading" };
                        if let Ok(it) = pipeline::set_job(&lib2, &id2, state, None, Some(pct as f32 / 100.0)) {
                            emit_job(&app2, &id2, it.job);
                        }
                    }
                };
                match core::transcribe_file(&st.http, &st.api, &key, &path, &opts, progress).await {
                    Ok(v) => return Ok((k, part, v)),
                    // On ne relance que si ElevenLabs n'a pas pu traiter le fichier :
                    // refus explicite (429, 503) ou coupure avant la fin de l'envoi.
                    // Une coupure après l'envoi complet pourrait être facturée deux fois.
                    Err(e)
                        if attempt < RETRY_DELAYS.len()
                            && !is_quota(&e)
                            && ([429, 503].contains(&e.status)
                                || ([0, 500, 502, 504].contains(&e.status) && sent.lock().unwrap()[k] < size)) =>
                    {
                        drop(_req);
                        let d = RETRY_DELAYS[attempt];
                        attempt += 1;
                        trace(&format!("  envoi {} : nouvel essai {attempt} après l'erreur {} ({})", short_id(&id), e.status, e.message.chars().take(120).collect::<String>()));
                        if let Ok(it) = pipeline::set_job(&lib, &id, "uploading", Some(format!("{} Nouvel essai dans {d} s.", friendly(&e))), None) {
                            emit_job(&app, &id, it.job);
                        }
                        tokio::time::sleep(Duration::from_secs(d)).await;
                        sent.lock().unwrap()[k] = 0;
                    }
                    Err(e) if e.status == 0 && sent.lock().unwrap()[k] >= size => {
                        return Err(ApiError::new(
                            0,
                            format!("connexion coupée pendant le traitement par ElevenLabs ({}). Vérifie ton solde avant de relancer.", e.message),
                        ))
                    }
                    Err(e) => return Err::<(usize, Option<Role>, Value), ApiError>(e),
                }
            }
        });
    }
    let mut got = vec![];
    while let Some(r) = tasks.join_next().await {
        got.push(r.map_err(err)??);
    }
    got.sort_by_key(|x| x.0);
    let responses: Vec<(Option<Role>, Value)> = got.into_iter().map(|(_, p, v)| (p, v)).collect();

    // 3. Assemblage et sauvegarde.
    let s = st.settings();
    let (lib2, id2, plan2, opts2) = (lib.clone(), id.to_string(), plan.clone(), opts.clone());
    tauri::async_runtime::spawn_blocking(move || pipeline::finish(&lib2, &id2, &plan2, &responses, &opts2, &s.my_name))
        .await
        .map_err(err)??;

    // 4. Coût réel : solde avant/après, comparé à l'estimation.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let after = core::balance(&st.http, &st.api, &key).await.ok();
    let alone = alone && st.jobs.lock().unwrap().len() <= 1;
    let (mut cost, measured) = measure_cost(estimated, plan.billed_seconds(), rate, before.as_ref(), after.as_ref(), alone);
    cost.estimated_eur = (eur * 100.0).round() / 100.0;
    trace(&format!(
        "coût {} : estimé {}, réel {}, reste {}{}",
        short_id(id),
        estimated.map(|e| format!("{e:.0}")).unwrap_or_else(|| "inconnu".into()),
        cost.actual.map(|a| format!("{a:.0}")).unwrap_or_else(|| "non mesuré".into()),
        cost.remaining.map(|r| format!("{r:.0}")).unwrap_or_else(|| "inconnu".into()),
        cost.note.as_ref().map(|n| format!(" ({n})")).unwrap_or_default()
    ));
    let rel = lib.load(id)?.current;
    let cost2 = cost.clone();
    lib.update(id, |i| {
        if let Some(r) = i.transcripts.iter_mut().rev().find(|r| Some(&r.dir) == rel.as_ref()) {
            r.cost = Some(cost2.clone());
        }
    })?;
    // Apprentissage du tarif réel du compte (minutes avec vocabulaire ×1,2).
    {
        let _g = st.settings_lock.lock().unwrap();
        let s = st.settings();
        let mut samples = s.rate_samples.clone();
        let mut pending = None;
        if let (Some(actual), Some(b)) = (measured, after.as_ref()) {
            let minutes = plan.billed_seconds() / 60.0 * if keyterms { core::KEYTERM_FACTOR } else { 1.0 };
            if minutes > 0.0 {
                samples.push([minutes, actual]);
                pending = b.count.zip(b.limit).map(|(c, l)| [c, l]);
            }
        }
        let _ = core::save_settings(&st.paths, &json!({ "rate_samples": samples, "pending_charge": pending }));
    }
    let _ = app.emit("settings-changed", ());
    Ok(())
}

/// Prix public de l'API ElevenLabs (Scribe : 0,22 $/h, vocabulaire +0,05 $/h), en euros.
fn api_eur(billed_seconds: f64, keyterms: bool) -> f64 {
    (0.22 + if keyterms { 0.05 } else { 0.0 }) * 0.92 * billed_seconds / 3600.0
}

/// ElevenLabs met parfois à jour le solde après coup : ce qui a été débité
/// entre la fin de la transcription précédente et maintenant lui est rattaché,
/// sauf recharge ou renouvellement entre-temps (plafond changé).
fn absorb_late_charge(st: &App, now: Option<&core::Balance>) {
    let _g = st.settings_lock.lock().unwrap();
    let s = st.settings();
    let Some([count_after, limit]) = s.pending_charge else { return };
    let mut samples = s.rate_samples.clone();
    if let (Some(c), Some(l), Some(last)) = (now.and_then(|b| b.count), now.and_then(|b| b.limit), samples.last_mut()) {
        let late = c - count_after;
        // Au-delà de 400 crédits/min, c'est sans doute autre chose (synthèse vocale…).
        if (l - limit).abs() < 0.5 && late > 0.0 && late <= last[0] * 400.0 {
            last[1] += late;
            trace(&format!("coût : {late:.0} crédits débités après coup, rattachés à la transcription précédente"));
        }
    }
    let _ = core::save_settings(&st.paths, &json!({ "rate_samples": samples, "pending_charge": null }));
}

/// Résumé des pistes finalisées, pour le journal : durée, parole, gain, écho.
fn describe_tracks(it: &library::Item) -> String {
    let tracks: Vec<String> = it
        .tracks
        .iter()
        .map(|t| format!("{} parole {:.0} % ({:.0} dBFS, bruit {:.0}), gain {:+.0} dB", t.role.stem(), t.activity.speech_ratio * 100.0, t.activity.speech_db, t.activity.floor_db, t.gain_db))
        .collect();
    format!(
        "{:.0} s ; {} ; écho {}{}",
        it.duration.unwrap_or(0.0),
        tracks.join(" ; "),
        it.echo.map(|e| format!("{e:.2}")).unwrap_or_else(|| "non mesurable".into()),
        if it.recovered { " ; récupéré après interruption" } else { "" }
    )
}

/// Début de l'identifiant (date et heure), sans le titre : le journal ne garde
/// ni noms ni sujets de conversation.
pub fn short_id(id: &str) -> String {
    id.chars().take(16).collect()
}

/// Compare l'estimation au coût mesuré par le solde. La mesure n'est retenue que
/// si elle est fiable : une seule transcription en cours, et pas de recharge ni
/// de renouvellement d'abonnement entre les deux lectures.
/// Renvoie aussi le débit brut mesuré (même nul), pour l'apprentissage du tarif.
fn measure_cost(estimated: Option<f64>, billed_seconds: f64, rate: Option<f64>, before: Option<&core::Balance>, after: Option<&core::Balance>, alone: bool) -> (library::Cost, Option<f64>) {
    let mut measured = None;
    let remaining = after.and_then(|b| b.remaining()).or_else(|| before.and_then(|b| b.remaining()));
    // Minutes restantes : seulement si le tarif réel est connu et non nul.
    let per_min = rate.filter(|r| *r >= 0.5);
    let remaining_minutes = remaining.zip(per_min).map(|(r, p)| r / p);
    let mut cost = library::Cost {
        estimated: estimated.map(f64::round),
        remaining: remaining.map(f64::round),
        remaining_minutes,
        low: match (remaining, estimated, remaining_minutes) {
            (Some(r), Some(e), Some(m)) => r < e || m < 30.0,
            _ => false,
        },
        ..Default::default()
    };
    match (before.and_then(|b| b.count), after.and_then(|b| b.count), before.and_then(|b| b.limit), after.and_then(|b| b.limit)) {
        (Some(c0), Some(c1), Some(l0), Some(l1)) if alone && (l0 - l1).abs() < 0.5 && c1 >= c0 => {
            let actual = c1 - c0;
            measured = Some(actual);
            cost.actual = Some(actual.round());
            if let Some(estimated) = estimated.filter(|e| billed_seconds >= 30.0 && *e >= 20.0) {
                let gap = (actual - estimated) / estimated;
                if actual < 0.2 * estimated {
                    // ElevenLabs débite souvent après coup : ce n'est pas un écart.
                    cost.actual = None;
                    cost.note = Some("débit pas encore visible sur le compte (ElevenLabs l'applique parfois plus tard)".into());
                } else if gap.abs() > 0.10 {
                    cost.note = Some(format!("écart de {:+.0} % avec l'estimation", gap * 100.0));
                }
            }
        }
        (Some(_), Some(_), _, _) if !alone => cost.note = Some("coût non mesuré : plusieurs transcriptions en même temps".into()),
        (Some(_), Some(_), _, _) => cost.note = Some("coût non mesuré : le solde a changé entre-temps (recharge ou renouvellement)".into()),
        _ => cost.note = Some("coût non mesuré : solde indisponible".into()),
    }
    (cost, measured)
}

#[cfg(test)]
mod cost_tests {
    use super::*;

    #[test]
    fn rappel_enregistrement_oublie() {
        let mut w = QuietWatch::default();
        assert_eq!(w.update(10.0, true), (0.0, false));
        assert_eq!(w.update(100.0, false), (90.0, false));
        assert_eq!(w.update(130.0, false), (120.0, true), "prévient au bout de 2 min de silence");
        assert_eq!(w.update(200.0, false), (190.0, false), "une seule fois par silence");
        assert_eq!(w.update(201.0, true), (0.0, false));
        assert!(w.update(330.0, false).1, "prévient de nouveau au silence suivant");
    }

    #[test]
    fn arret_brutal_fin_du_journal_de_la_session() {
        let j = "[a] démarrage de Verbatim 4.4.0 (windows)\n[a] fermeture de Verbatim\n\
                 [b] démarrage de Verbatim 4.4.1 (windows)\n[b] enregistrement lancé\n[b] PLANTAGE : index out of bounds\n\
                 [c] démarrage de Verbatim 4.4.1 (windows)\n[c] session précédente interrompue";
        let c = crash_report("4.4.1", j);
        assert!(c.panicked);
        assert_eq!(c.tail.last().unwrap(), "[b] PLANTAGE : index out of bounds");
        assert!(!c.tail.iter().any(|l| l.starts_with("[c]")));
        // Un plantage d'une session plus ancienne ne compte pas pour la dernière.
        let j = "[a] démarrage de Verbatim 4.4.0\n[a] PLANTAGE : x\n[b] démarrage de Verbatim 4.4.1\n[b] enregistrement lancé\n[c] démarrage de Verbatim 4.4.1";
        assert!(!crash_report("4.4.1", j).panicked);
        assert!(crash_report("4.4.1", "").tail.is_empty());
    }

    #[test]
    fn adresse_de_contact() {
        assert!(valid_contact("prenom.nom+verbatim@exemple.fr"));
        for bad in ["", "sans-arobase", "a@b", "a b@c.fr", "a@c.fr?cc=x@y.fr", "a@c.fr&body=x", "a\"@c.fr"] {
            assert!(!valid_contact(bad), "{bad}");
        }
    }

    #[test]
    fn journal_partage_sans_titres() {
        let lib = r"C:\Users\Manuel\Documents\Verbatim";
        let home = r"C:\Users\Manuel";
        let l = r"[..] finalisation 2026-11-03 14h00 : ÉCHEC accès refusé C:\Users\Manuel\Documents\Verbatim\2026-11-03 14h00 Point avec Jean\micro.wav";
        let out = sanitize_line(l, lib, home);
        assert!(!out.contains("Jean") && !out.contains("Manuel"), "{out}");
        assert!(out.contains(r"<bibliothèque>\2026-11-03 14h00…\micro.wav"), "{out}");
        assert_eq!(sanitize_line(r"journal C:\Users\Manuel\AppData", lib, home), r"journal %USERPROFILE%\AppData");
    }
    fn bal(count: f64, limit: f64) -> core::Balance {
        core::Balance { count: Some(count), limit: Some(limit), tier: None, reset: None }
    }

    #[test]
    fn cout_reel_et_ecarts() {
        // Tarif connu (20 crédits/min) : 36 min, 720 estimés, 730 réels → pas d'alerte.
        let (c, _) = measure_cost(Some(720.0), 2160.0, Some(20.0), Some(&bal(10_000.0, 100_000.0)), Some(&bal(10_730.0, 100_000.0)), true);
        assert_eq!((c.actual, c.note.as_deref(), c.low), (Some(730.0), None, false));
        assert_eq!(c.remaining, Some(89_270.0));
        assert_eq!(c.remaining_minutes.map(|m| m.round()), Some(4464.0));
        // Écart de +25 % signalé.
        let (c, _) = measure_cost(Some(1000.0), 1800.0, Some(33.0), Some(&bal(0.0, 100_000.0)), Some(&bal(1_250.0, 100_000.0)), true);
        assert_eq!(c.note.as_deref(), Some("écart de +25 % avec l'estimation"));
        // Recharge entre-temps : pas de mesure, pas de fausse alerte.
        let (c, _) = measure_cost(Some(1000.0), 1800.0, Some(33.0), Some(&bal(50_000.0, 100_000.0)), Some(&bal(60_000.0, 200_000.0)), true);
        assert!(c.actual.is_none() && c.note.unwrap().contains("recharge"));
        // Tarif encore inconnu : ni estimation, ni alerte de solde.
        let (c, _) = measure_cost(None, 2855.0, None, Some(&bal(76_264.0, 100_000.0)), Some(&bal(76_264.0, 100_000.0)), true);
        assert_eq!((c.actual, c.estimated, c.low, c.note.as_deref()), (Some(0.0), None, false, None));
        // Débit pas encore visible (ElevenLabs débite après coup) : pas de faux écart de -100 %.
        let (c, measured) = measure_cost(Some(829.0), 5431.0, Some(9.2), Some(&bal(1590.0, 37_472.0)), Some(&bal(1590.0, 37_472.0)), true);
        assert_eq!((c.actual, measured), (None, Some(0.0)));
        assert!(c.note.unwrap().contains("pas encore visible"));
        // Solde bas avec un tarif connu.
        let (c, _) = measure_cost(Some(11880.0), 2160.0, Some(330.0), Some(&bal(80_000.0, 100_000.0)), Some(&bal(91_880.0, 100_000.0)), true);
        assert!(c.low, "reste 8 120 < 11 880");
        assert_eq!(short_id("2026-11-03 14h00 Point avec Jean"), "2026-11-03 14h00");
    }
}

// ---------------------------------------------------------------------------
// Corrections et exports
// ---------------------------------------------------------------------------
#[tauri::command]
fn attribution_save(app: AppHandle, st: St<'_>, id: String, attribution: Attribution) -> Res<Transcript> {
    let lib = st.lib();
    let item = lib.load(&id)?;
    let rel = item.current.clone().ok_or(ApiError::new(404, "aucune transcription"))?;
    let mut t = lib.current_transcript(&item).ok_or(ApiError::new(404, "transcription illisible"))?;
    let before = t.clone();
    t.apply(&attribution).map_err(|e| ApiError::new(400, e))?;
    lib.save_transcript(&item, &rel, &t)?;
    // Les corrections disent où l'attribution automatique se trompe.
    let moved = before.segments.iter().zip(&t.segments).filter(|(a, b)| a.speaker != b.speaker).count();
    let renamed = t.speakers.iter().filter(|s| before.speakers.iter().any(|b| b.id == s.id && b.name != s.name)).count();
    trace(&format!(
        "correction {} : {} → {} voix, {} renommée(s), {}/{} paragraphe(s) réattribué(s), mode {:?}",
        short_id(&id),
        before.speakers.len(),
        t.speakers.len(),
        renamed,
        moved,
        t.segments.len(),
        t.mode
    ));
    let names: Vec<Value> = t.speakers.iter().map(|s| json!(s.name)).collect();
    let s = st.settings();
    let mut known: Vec<Value> = names.into_iter().filter(|n| !n.as_str().unwrap_or("").starts_with("Locuteur")).collect();
    known.extend(s.names.iter().map(|n| json!(n)));
    let mut seen = std::collections::HashSet::new();
    known.retain(|n| seen.insert(n.as_str().unwrap_or("").to_lowercase()));
    let _ = core::save_settings(&st.paths, &json!({ "names": known }));
    emit_item(&app, &lib, &id);
    Ok(t)
}

#[tauri::command]
fn transcript_reset(app: AppHandle, st: St<'_>, id: String) -> Res<Transcript> {
    let lib = st.lib();
    let t = pipeline::rebuild(&lib, &id, &st.settings().my_name)?;
    emit_item(&app, &lib, &id);
    Ok(t)
}

#[tauri::command]
async fn export(app: AppHandle, st: St<'_>, id: String, format: String) -> Res<Option<String>> {
    let lib = st.lib();
    let item = lib.load(&id)?;
    let t = lib.current_transcript(&item).ok_or(ApiError::new(404, "aucune transcription"))?;
    let (text, ext, label) = match format.as_str() {
        "md" => (transcript::export_md(&t, &item.title, item.duration), "md", "Markdown"),
        "srt" => (transcript::export_srt(&t), "srt", "Sous-titres"),
        _ => (transcript::export_txt(&t, &item.title, item.duration), "txt", "Texte"),
    };
    let name = core::safe_file_name(&item.title, ext);
    let dir = lib.dir(&id)?;
    let target = tauri::async_runtime::spawn_blocking(move || {
        app.dialog().file().set_title("Exporter").set_directory(dir).set_file_name(name).add_filter(label, &[ext]).blocking_save_file()
    })
    .await
    .map_err(err)?;
    let Some(path) = target.and_then(|f| f.into_path().ok()) else { return Ok(None) };
    core::write_text_file(&path, &text)?;
    Ok(Some(path.to_string_lossy().into_owned()))
}

#[tauri::command]
async fn pick_library_dir(app: AppHandle, st: St<'_>) -> Res<Option<String>> {
    let cur = st.lib().root.clone();
    let p = tauri::async_runtime::spawn_blocking(move || app.dialog().file().set_title("Dossier de la bibliothèque").set_directory(cur).blocking_pick_folder())
        .await
        .map_err(err)?;
    Ok(p.and_then(|f| f.into_path().ok()).map(|p| p.to_string_lossy().into_owned()))
}

// ---------------------------------------------------------------------------
// Lancement
// ---------------------------------------------------------------------------
pub fn run() {
    let paths = Paths::system();
    open_journal(paths.data_dir.join("journal.txt"));
    {
        let s = core::load_settings(&paths);
        trace(&format!(
            "démarrage de Verbatim {} ({}) : sources micro={} pc={}, mode {}, transcription auto {}, vocabulaire {} terme(s), thème {}, agenda {}, mises à jour {}",
            core::VERSION,
            std::env::consts::OS,
            s.rec_mic,
            s.rec_pc,
            s.mode,
            s.auto_transcribe,
            s.keyterms.lines().filter(|l| !l.trim().is_empty()).count(),
            s.theme,
            if calendar::load_url(&paths).is_some() { "connecté" } else { "non connecté" },
            if update::REPO.is_some() { "actives" } else { "désactivées" }
        ));
    }
    let settings = core::load_settings(&paths);
    let lib = Arc::new(Library::open(&paths.library(&settings)).or_else(|_| Library::open(&paths.out_dir)).expect("bibliothèque inaccessible"));
    let cal_url = calendar::load_url(&paths);
    let state = Arc::new(App {
        keys: Mutex::new(KeyStore::load(&paths)),
        paths,
        api: api_base(),
        http: core::http_client(),
        settings_lock: Mutex::new(()),
        lib: RwLock::new(lib),
        clock: Arc::new(SystemClock::new()),
        rec: Mutex::new(None),
        jobs: Mutex::new(HashMap::new()),
        items_sem: Arc::new(tokio::sync::Semaphore::new(2)),
        requests_sem: Arc::new(tokio::sync::Semaphore::new(2)),
        busy: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        update: Mutex::new(None),
        crash: Mutex::new(None),
        cal_url: Mutex::new(cal_url),
        cal_cache: Mutex::new(None),
        cal_failing: AtomicBool::new(false),
    });

    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            if let Some(w) = app.get_webview_window("main") {
                let _ = w.unminimize();
                let _ = w.show();
                let _ = w.set_focus();
            }
        }))
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .manage(state.clone())
        .setup(move |app| {
            let st = state.clone();
            let lib = st.lib();
            let _ = app.asset_protocol_scope().allow_directory(&lib.root, true);
            let handle = app.handle().clone();
            update::cleanup(&st.paths.data_dir);
            begin_session(&st);
            if update::REPO.is_some() {
                let (st_u, h_u) = (st.clone(), handle.clone());
                tauri::async_runtime::spawn(async move {
                    tokio::time::sleep(Duration::from_secs(4)).await;
                    if let Ok(Some(info)) = update::check(&st_u.http).await {
                        *st_u.update.lock().unwrap() = Some(info.clone());
                        let _ = h_u.emit("update-available", info);
                    }
                });
            }
            // Reprise : anciennes transcriptions, enregistrements interrompus.
            std::thread::spawn(move || {
                let s = st.settings();
                if lib.migrate_legacy(&s.my_name) > 0 {
                    let _ = handle.emit("library-reset", ());
                }
                for id in lib.startup_scan() {
                    let _busy = BusyGuard::new(&st.busy);
                    trace(&format!("reprise de {}", short_id(&id)));
                    let _ = pipeline::finalize_item(&lib, &id, true, |p| emit_progress(&handle, &id, "finalize", p));
                    emit_item(&handle, &lib, &id);
                }
            });
            Ok(())
        })
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                let app = window.app_handle().clone();
                let st = app.state::<Arc<App>>().inner().clone();
                let recording = st.rec.lock().unwrap().is_some();
                let jobs = !st.jobs.lock().unwrap().is_empty();
                let busy = st.busy.load(Ordering::SeqCst) > 0;
                if !recording && !jobs && !busy {
                    return;
                }
                api.prevent_close();
                let msg = if recording {
                    "Un enregistrement est en cours. Si tu fermes, il est arrêté et conservé : Verbatim le finalisera au prochain lancement."
                } else if busy && !jobs {
                    "Verbatim termine l'enregistrement d'une conversation ou un import. Si tu fermes, l'audio est conservé et le travail reprendra au prochain lancement (un import devra être relancé)."
                } else {
                    "Une transcription est en cours. Si tu fermes maintenant, elle sera perdue et peut-être facturée quand même."
                };
                let w = window.clone();
                app.dialog()
                    .message(msg)
                    .title("Verbatim")
                    .kind(MessageDialogKind::Warning)
                    .buttons(MessageDialogButtons::OkCancelCustom("Fermer quand même".into(), "Continuer".into()))
                    .show(move |quit| {
                        if quit {
                            if let Some(active) = st.rec.lock().unwrap().take() {
                                active.ticker_stop.store(true, Ordering::SeqCst);
                                let _ = active.recorder.stop();
                            }
                            for (_, h) in st.jobs.lock().unwrap().drain() {
                                h.abort();
                            }
                            let _ = w.destroy();
                        }
                    });
            }
        })
        .invoke_handler(tauri::generate_handler![
            app_state,
            key_set,
            key_clear,
            settings_set,
            balance,
            devices,
            rec_start,
            rec_pause,
            rec_stop,
            library_list,
            library_search,
            item_get,
            item_rename,
            item_trash,
            open_folder,
            open_trash,
            open_url,
            pick_files,
            import_paths,
            estimate,
            transcribe,
            transcribe_cancel,
            attribution_save,
            transcript_reset,
            export,
            pick_library_dir,
            calendar_state,
            calendar_set,
            calendar_now,
            calendar_around,
            item_link_event,
            person_rename,
            update_check,
            log_ui,
            journal_show,
            bug_capture,
            bug_context,
            reveal_file,
            update_install,
            update_install_file,
            update_rollback,
            crash_context,
            crash_dismiss
        ])
        .build(tauri::generate_context!())
        .expect("échec du lancement de Verbatim")
        .run(|app, event| {
            if let tauri::RunEvent::Exit = event {
                end_session(&app.state::<Arc<App>>());
                trace("fermeture de Verbatim");
            }
        });
}

/// `Verbatim.exe --capture-test image.png` : vérifie la capture et le
/// presse-papiers sur le bureau (diagnostic).
pub fn cli_capture_test(out: &str) -> bool {
    #[cfg(windows)]
    {
        let hwnd = unsafe { windows::Win32::UI::WindowsAndMessaging::GetDesktopWindow() };
        let res = wincap::capture(hwnd).and_then(|s| wincap::png(&s).map(|p| (s, p))).and_then(|(s, p)| {
            std::fs::write(out, &p).map_err(|e| e.to_string())?;
            wincap::to_clipboard(&s, &p).map(|_| format!("{}x{}", s.width, s.height))
        });
        let _ = std::fs::write(format!("{out}.txt"), match &res { Ok(d) => format!("OK {d}"), Err(e) => format!("ÉCHEC {e}") });
        res.is_ok()
    }
    #[cfg(not(windows))]
    {
        let _ = out;
        false
    }
}

/// `Verbatim.exe --install-update fichier rapport.txt` : installe une version
/// (exe ou zip) sans ouvrir la fenêtre. Sert aux tests et en dépannage.
pub fn cli_install(file: &str, report: &str) -> bool {
    let p = Paths::system();
    let res = update::stage_file(&p.data_dir, Path::new(file))
        .and_then(|c| update::probe(&c).map(|v| (c, v)))
        .and_then(|(c, v)| update::swap(&c).map(|_| v));
    let _ = std::fs::write(report, match &res {
        Ok(v) => format!("OK : Verbatim {v} installé. Relance Verbatim."),
        Err(e) => format!("ÉCHEC : {e}"),
    });
    res.is_ok()
}

/// `Verbatim.exe --selftest rapport.txt` : chiffrement, dossiers, audio, sans fenêtre.
/// `Verbatim.exe --audio-test rapport.txt` : capture réelle de quelques secondes.
pub fn selftest(report: &str, audio_test: bool) -> bool {
    let _ = std::fs::remove_file(report);
    open_journal(PathBuf::from(report));
    trace("test en cours (ce fichier sera remplacé par le rapport complet)");
    let mut lines = vec![format!("Verbatim {} {}", core::VERSION, if audio_test { "audio-test" } else { "selftest" })];
    let mut ok = true;
    let mut check = |name: &str, pass: bool, detail: String| {
        ok &= pass;
        let line = format!("{} {name} {detail}", if pass { "OK  " } else { "ÉCHEC" });
        trace(&line);
        lines.push(line);
    };
    let p = Paths::system();
    let s = core::load_settings(&p);
    check("bibliothèque", true, p.library(&s).display().to_string());
    check("DPAPI réel", vault::IS_REAL, String::new());
    let secret = b"sk_selftest_0123456789";
    match vault::protect(secret) {
        Ok(blob) => {
            check("chiffrement", !blob.windows(secret.len()).any(|w| w == secret), format!("{} octets", blob.len()));
            check("déchiffrement", vault::unprotect(&blob).map(|b| b == secret).unwrap_or(false), String::new());
        }
        Err(e) => check("chiffrement", false, e.to_string()),
    }
    // Chaîne audio complète : WAV → FLAC → décodage → 16 kHz.
    let dir = std::env::temp_dir().join(format!("verbatim-selftest-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let chain = (|| -> std::io::Result<f64> {
        let mut w = audio::WavWriter::create(&recorder::wav_path(&dir, Role::Mic), audio::STORE_RATE)?;
        let x: Vec<f32> = (0..audio::STORE_RATE * 2).map(|i| 0.3 * (i as f32 * 0.05).sin()).collect();
        w.write(&x)?;
        w.finish()?;
        let f = recorder::finalize(&dir, &[Role::Mic], false, |_| {})?;
        let n = audio::decode_mono(&dir.join("micro.flac"), audio::UPLOAD_RATE, |_| true)?;
        Ok(f.duration + n as f64 / 1e9)
    })();
    check("chaîne audio", chain.as_ref().map(|d| (d - 2.0).abs() < 0.01).unwrap_or(false), format!("{chain:?}"));
    let _ = std::fs::remove_dir_all(&dir);
    #[cfg(windows)]
    if audio_test {
        let (diag, pass) = capture_win::diagnose(4.0);
        check("capture micro et son du PC", pass, "(détail ci-dessous)".into());
        let (rec, rec_ok) = capture_win::record_check(10.0);
        check("enregistrement réel de 10 s", rec_ok, "(détail ci-dessous)".into());
        lines.push("--- capture (4 s par source) ---".into());
        lines.extend(diag);
        lines.push("--- enregistrement micro + son du PC (10 s) ---".into());
        lines.extend(rec);
    }
    #[cfg(not(windows))]
    let _ = audio_test;
    lines.push(if ok { "RÉSULTAT : tout est bon".into() } else { "RÉSULTAT : au moins un échec".into() });
    let _ = std::fs::write(report, lines.join("\r\n"));
    ok
}
