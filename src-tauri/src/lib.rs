mod background;
mod favicon;
mod herdr;
mod herdr_follow;
#[cfg(windows)]
mod wezterm;
mod quota;
mod remote;
mod sessions;
mod steps;
mod topics;
mod transcript;
mod window;

use herdr::{HerdrCache, HerdrPlace};
use serde::Serialize;
use sessions::{LiveSession, Profile};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use transcript::{AgentRun, Context, Stats, Transcript};

/// Für beendete Sessions reicht das Dateiende: Titel, letzte Anfrage und letzter Schritt stehen dort.
const TAIL_BYTES: u64 = 300_000;
/// So viele Subagents bekommt eine Karte höchstens (laufende zuerst); ab vier Zeilen scrollt die Liste.
const CARD_AGENTS: usize = 20;

/// Profile und Logins ändern sich selten; `.claude.json` muss nicht alle 2 s gelesen werden.
const PROFILE_TTL: Duration = Duration::from_secs(30);
/// So viele beendete Sessions bleiben vollständig gelesen im Speicher (zuletzt geöffnete), laufende immer.
const DETAIL_KEEP: usize = 8;

#[derive(Default)]
struct AppState {
    tails: Mutex<HashMap<PathBuf, (u64, Stats)>>,
    details: Mutex<HashMap<String, Transcript>>,
    profiles: Mutex<Option<(Instant, Vec<Profile>)>>,
    herdr: Mutex<HerdrCache>,
    topics: topics::Topics,
    quota: quota::QuotaCache,
    /// Wann ein vollständig gelesenes Transkript zuletzt gebraucht wurde; zum Aufräumen von `details`
    detail_used: Mutex<HashMap<String, Instant>>,
    machines: remote::Machines,
    /// App-Cache; dort liegen die Spiegel der Transkripte anderer Machines
    cache_dir: OnceLock<PathBuf>,
}

/// ID dieses Rechners im Machine-Umschalter; die anderen tragen ihre herdr-Machine-ID
const LOCAL_MACHINE: &str = "local";

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SessionRow {
    session_id: String,
    live: bool,
    /// busy | idle | blocked | … aus `sessions/<pid>.json`; bei beendeten Sessions "ended"
    status: String,
    /// Warum die Session steht (Meldung zum Nutzungslimit), sonst leer
    note: String,
    name: String,
    /// The name is one the user gave. Claude Code's own title already stands on the card as "Gestartet als".
    name_given: bool,
    pid: Option<u32>,
    entrypoint: String,
    account: String,
    herdr: Option<HerdrPlace>,
    cwd: String,
    started_at: i64,
    title: String,
    first_prompt: String,
    current_task: String,
    current_task_is_first: bool,
    /// Von Haiku formulierter Titel des aktuellen Themas; leer, solange Claudes Titel noch passt
    topic: String,
    /// Ein Titel ist unterwegs (Claudes eigener oder ein Thema von Haiku); bis dahin keine Anfrage als Überschrift
    title_pending: bool,
    last_prompt: String,
    prompts: u32,
    last_action: String,
    last_model: String,
    last_t: i64,
    /// Wann Claude mit der letzten Aufgabe fertig wurde; nur sinnvoll, solange `status` idle/done ist
    finished_at: i64,
    context: Option<Context>,
    agents: Vec<AgentRun>,
    agents_total: usize,
    agents_running: usize,
    /// Background work Claude still waits for, see `background.rs`
    background: u32,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Overview {
    /// Die Machine, deren Sessions `live` und `recent` zeigen
    machine: String,
    machines: Vec<MachineSummary>,
    live: Vec<SessionRow>,
    recent: Vec<SessionRow>,
    profiles: Vec<Profile>,
    herdr_available: bool,
}

/// Ein Eintrag im Machine-Umschalter, mit den Zählern, die die Kopfzeile für die gezeigte Machine hat
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct MachineSummary {
    id: String,
    label: String,
    /// Rechnername bzw. SSH-Ziel, für den Tooltip
    host: String,
    /// windows | macos | linux; leer, solange eine Machine noch nie geantwortet hat
    os: String,
    local: bool,
    connecting: bool,
    connected: bool,
    error: Option<String>,
    live: usize,
    approval: usize,
    busy: usize,
    waiting: usize,
}

impl MachineSummary {
    /// Gleiche Regeln wie die Zähler in der Kopfzeile (`format.ts`)
    fn count(mut self, rows: &[SessionRow]) -> Self {
        self.live = rows.len();
        for r in rows {
            match r.status.as_str() {
                "blocked" | "waiting" => self.approval += 1,
                "busy" | "shell" | "background" => self.busy += 1,
                "idle" | "done" if r.prompts > 0 => self.waiting += 1,
                _ => {}
            }
        }
        self
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Detail {
    session_id: String,
    live: Option<LiveSession>,
    status: String,
    account: String,
    herdr: Option<HerdrPlace>,
    topic: String,
    title_pending: bool,
    /// Background work Claude still waits for, see `background.rs`
    background: u32,
    stats: Stats,
}

impl AppState {
    fn profiles(&self) -> Vec<Profile> {
        let mut cache = self.profiles.lock().unwrap();
        match &*cache {
            Some((at, p)) if at.elapsed() < PROFILE_TTL => p.clone(),
            _ => {
                let p = sessions::profiles();
                *cache = Some((Instant::now(), p.clone()));
                p
            }
        }
    }

    fn tail(&self, path: &Path) -> Stats {
        let len = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
        let mut cache = self.tails.lock().unwrap();
        if let Some((cached_len, stats)) = cache.get(path) {
            if *cached_len == len {
                return stats.clone();
            }
        }
        let stats = Transcript::tail(path, TAIL_BYTES).unwrap_or_default();
        cache.insert(path.to_path_buf(), (len, stats.clone()));
        stats
    }

    /// Vollständig ausgewertetes Transkript; nach dem ersten Lesen kommen nur noch neue Zeilen dazu.
    /// Laufende Sessions brauchen das: Bilder in Tool-Ergebnissen füllen sonst das ganze gelesene Dateiende.
    fn full<R>(&self, session_id: &str, path: impl FnOnce() -> Option<PathBuf>, f: impl FnOnce(&Stats) -> R) -> Result<R, String> {
        let mut details = self.details.lock().unwrap();
        if !details.contains_key(session_id) {
            let path = path().ok_or_else(|| format!("Kein Transkript für Session {session_id} gefunden"))?;
            details.insert(session_id.to_string(), Transcript::open(path));
        }
        self.detail_used.lock().unwrap().insert(session_id.to_string(), Instant::now());
        let t = details.get_mut(session_id).expect("eben eingefügt");
        t.refresh().map_err(|e| format!("Transkript nicht lesbar: {e}"))?;
        Ok(f(&t.stats))
    }

    /// Hält die Zwischenspeicher klein, auch wenn die App tagelang läuft: Dateienden nur für die gerade
    /// gelistete „Zuletzt“-Auswahl, vollständige Transkripte für laufende plus die zuletzt geöffneten.
    fn evict(&self, live_ids: &HashSet<String>, recent_paths: &HashSet<PathBuf>) {
        self.tails.lock().unwrap().retain(|p, _| recent_paths.contains(p));
        let mut used = self.detail_used.lock().unwrap();
        let mut ended: Vec<(String, Instant)> =
            used.iter().filter(|(id, _)| !live_ids.contains(id.as_str())).map(|(id, t)| (id.clone(), *t)).collect();
        if ended.len() <= DETAIL_KEEP {
            return;
        }
        ended.sort_by_key(|(_, t)| std::cmp::Reverse(*t));
        let mut details = self.details.lock().unwrap();
        for (id, _) in ended.into_iter().skip(DETAIL_KEEP) {
            details.remove(&id);
            used.remove(&id);
        }
    }

    fn remotes(&self) -> Vec<Arc<remote::Remote>> {
        match self.cache_dir.get() {
            Some(dir) => self.machines.remotes(dir),
            None => Vec::new(),
        }
    }

    /// Die andere Machine mit dieser ID; `None` für diesen Rechner (und für unbekannte IDs)
    fn remote(&self, machine: Option<&str>) -> Option<Arc<remote::Remote>> {
        let id = machine.filter(|m| *m != LOCAL_MACHINE)?;
        self.remotes().into_iter().find(|r| r.id == id)
    }

    fn herdr_places(&self, live: &[LiveSession]) -> HashMap<u32, HerdrPlace> {
        let pids: HashSet<u32> = live.iter().map(|l| l.pid).collect();
        self.herdr.lock().unwrap().places(&pids)
    }
}

/// herdr liest den Zustand am Terminal ab und liegt damit näher an dem, was man sieht, als
/// `sessions/<pid>.json` (das z. B. nach einem Befehl noch „shell“ meldet, obwohl Claude fertig ist).
/// Ausnahme: Hat Claude Code selbst „idle“ geschrieben, ist der Zug sicher vorbei. herdr bleibt
/// manchmal auf „working“ hängen, dann stünde die Karte ewig auf „Arbeitet“.
fn status(live: Option<&LiveSession>, herdr: Option<&HerdrPlace>, stats: &Stats) -> String {
    let Some(live) = live else { return "ended".into() };
    let status: String = match herdr.map(|h| h.status.as_str()) {
        Some("working") if live.status.as_deref() == Some("idle") => "idle".into(),
        Some("working") => "busy".into(),
        Some(s @ ("blocked" | "idle" | "done")) => s.into(),
        _ => live.status.clone().unwrap_or_else(|| "idle".into()),
    };
    // Claude's turn is over, but it still waits for a build, an agent or a review it started
    let turn_over = matches!(status.as_str(), "idle" | "done");
    if turn_over && background_running(stats, Some(live)) > 0 {
        return "background".into();
    }
    status
}

/// Background work still running, counting only what the current Claude process started: a
/// restarted or resumed process lost the rest, and no notice about it will ever arrive.
fn background_running(stats: &Stats, live: Option<&LiveSession>) -> u32 {
    let Some(live) = live else { return 0 };
    let since = live.started_at.unwrap_or(0);
    stats.background_launches.iter().filter(|&&t| t >= since).count() as u32
}

/// Der Statuswechsel auf „idle“ ist der genaue Zeitpunkt, an dem Claude fertig wurde. Meldet die
/// Session-Datei etwas anderes (herdr ist schneller), ist der letzte Transkript-Eintrag die beste Näherung.
fn finished_at(stats: &Stats, live: Option<&LiveSession>) -> i64 {
    match live {
        // Waiting for background work ends with its last notice, after Claude's turn went idle
        Some(l) if l.status.as_deref() == Some("idle") => l.status_updated_at.unwrap_or(stats.last_t).max(stats.background_ended_at),
        _ => stats.last_t,
    }
}

/// So lange nach der ersten Anfrage wird auf Claudes eigenen Titel gewartet; kommt keiner, steht danach die Anfrage da.
const TITLE_WAIT_MS: i64 = 30_000;

/// Kommt gleich ein Titel? Claude Code schreibt seinen Titel ein paar Sekunden nach der ersten Anfrage,
/// das Thema nach einem Wechsel liefert Haiku. Bis dahin soll die Überschrift nicht kurz die Anfrage zeigen.
fn title_pending(stats: &Stats, topic: &str, topics: &topics::Topics, session_id: &str) -> bool {
    let switched = !stats.current_task.is_empty() && !stats.current_task_is_first;
    if switched {
        return topic.is_empty() && topics.pending(session_id);
    }
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0);
    stats.title.is_empty() && stats.prompt_log.first().is_some_and(|p| now - p.t < TITLE_WAIT_MS)
}

/// A subagent still marked running although nothing can end it any more: the session is over, or
/// its Claude process was restarted or resumed after the agent started. No notice will ever arrive.
/// It ended, as far as anyone can tell, when that process started or with the session's last entry.
fn settle_agents(agents: &mut [AgentRun], live: Option<&LiveSession>, last_t: i64) {
    let since = live.map(|l| l.oldest_started_at.or(l.started_at).unwrap_or(0));
    for a in agents.iter_mut().filter(|a| a.status == "running") {
        if since.is_none_or(|since| a.started < since) {
            a.status = "stopped".into();
            a.finished = Some(since.unwrap_or(last_t).max(a.started));
        }
    }
}

/// The subagents of the current request, running ones first. Agents of earlier requests are done
/// and belong to the detail view; on the card they read as if they were part of the task at hand
/// (Jonas, 18.12.2026). One that still runs from an earlier request stays, and so does one that
/// reported back during this request: its result is news for the task at hand.
fn card_agents(stats: &Stats, live: Option<&LiveSession>) -> Vec<AgentRun> {
    let mut agents = stats.agents.clone();
    settle_agents(&mut agents, live, stats.last_t);
    let since = stats.task_started;
    agents.retain(|a| a.status == "running" || a.started >= since || a.finished.is_some_and(|t| t >= since));
    agents.sort_by_key(|a| (a.status != "running", -a.started));
    agents
}

fn row(stats: &Stats, session_id: String, account: String, live: Option<&LiveSession>, herdr: Option<HerdrPlace>) -> SessionRow {
    let agents = card_agents(stats, live);
    SessionRow {
        live: live.is_some(),
        status: status(live, herdr.as_ref(), stats),
        note: live.and_then(|l| l.note.clone()).unwrap_or_default(),
        name: live.and_then(|l| l.name.clone()).unwrap_or_default(),
        name_given: live.is_some_and(|l| l.name_source.as_deref() != Some("auto")),
        pid: live.map(|l| l.pid),
        entrypoint: live.and_then(|l| l.entrypoint.clone()).unwrap_or_default(),
        account,
        herdr,
        // Das Transkript kennt den aktuellen Ordner (nach `cd`), die Session-Datei nur den Startordner.
        cwd: if stats.cwd.is_empty() { live.and_then(|l| l.cwd.clone()).unwrap_or_default() } else { stats.cwd.clone() },
        started_at: live.and_then(|l| l.started_at).unwrap_or(stats.first_t),
        session_id,
        title: stats.title.clone(),
        first_prompt: stats.first_prompt.clone(),
        current_task: stats.current_task.clone(),
        current_task_is_first: stats.current_task_is_first,
        topic: String::new(),
        title_pending: false,
        last_prompt: stats.last_prompt.clone(),
        prompts: stats.prompts,
        last_action: stats.last_action.clone(),
        last_model: stats.last_model.clone(),
        last_t: stats.last_t,
        finished_at: finished_at(stats, live),
        context: stats.context.clone(),
        agents_total: agents.len(),
        agents_running: agents.iter().filter(|a| a.status == "running").count(),
        agents: agents.into_iter().take(CARD_AGENTS).collect(),
        background: background_running(stats, live),
    }
}

#[tauri::command]
async fn overview(recent_limit: usize, machine: Option<String>, state: tauri::State<'_, AppState>) -> Result<Overview, String> {
    let profiles = state.profiles();
    let live = sessions::live_sessions(&profiles);
    let mut places = state.herdr_places(&live);
    let herdr_available = !places.is_empty();
    let local_rows: Vec<SessionRow> = live
        .iter()
        .map(|l| {
            let place = places.remove(&l.pid);
            live_row(&state, l, place, Some(&l.profile_dir), || sessions::find_transcript(&l.profile_dir, &l.session_id))
        })
        .collect();

    // Alle Machines rechnen ihre Karten, damit der Umschalter auch für die verdeckten Freigaben zeigt.
    // Für andere Machines ist das billig: Ihre Spiegel werden wie lokale Transkripte nur fortgelesen.
    let mut summaries = vec![local_summary().count(&local_rows)];
    let mut live_ids: HashSet<String> = live.iter().map(|l| l.session_id.clone()).collect();
    let mut shown: Option<(Arc<remote::Remote>, remote::View, Vec<SessionRow>)> = None;
    for r in state.remotes() {
        let view = r.view();
        let rows: Vec<SessionRow> = view
            .live
            .iter()
            .map(|l| {
                let path = r.full_path(&l.session_id);
                live_row(&state, l, view.places.get(&l.session_id).cloned(), None, || path.is_file().then_some(path.clone()))
            })
            .collect();
        live_ids.extend(view.live.iter().map(|l| l.session_id.clone()));
        summaries.push(remote_summary(&r, &view).count(&rows));
        if machine.as_deref() == Some(r.id.as_str()) {
            shown = Some((r, view, rows));
        }
    }

    let (machine, live_rows, recent_rows, profiles, herdr_available, recent_paths) = match shown {
        Some((r, view, rows)) => {
            let (recent_rows, paths) = remote_recent_rows(&state, &r, &view, recent_limit);
            (r.id.clone(), rows, recent_rows, view.profiles, !view.places.is_empty(), paths)
        }
        None => {
            let (recent_rows, paths) = local_recent_rows(&state, &profiles, &live_ids, recent_limit);
            (LOCAL_MACHINE.to_string(), local_rows, recent_rows, profiles, herdr_available, paths)
        }
    };
    state.evict(&live_ids, &recent_paths);
    Ok(Overview { machine, machines: summaries, live: live_rows, recent: recent_rows, profiles, herdr_available })
}

/// Karte einer laufenden Session. `profile_dir` bestimmt das Abo für Haiku-Titel; ohne (andere
/// Machine) nimmt `claude -p` das Standardprofil dieses Rechners.
fn live_row(
    state: &AppState,
    l: &LiveSession,
    place: Option<HerdrPlace>,
    profile_dir: Option<&Path>,
    path: impl FnOnce() -> Option<PathBuf>,
) -> SessionRow {
    let id = l.session_id.clone();
    // Eine frisch gestartete Session hat noch kein Transkript.
    state
        .full(&id, path, |s| {
            let mut r = row(s, id.clone(), l.account.clone(), Some(l), place.clone());
            r.topic = state.topics.topic(&id, s, profile_dir, true);
            r.title_pending = title_pending(s, &r.topic, &state.topics, &id);
            r
        })
        .unwrap_or_else(|_| row(&Stats::default(), id.clone(), l.account.clone(), Some(l), place.clone()))
}

fn local_recent_rows(state: &AppState, profiles: &[Profile], live_ids: &HashSet<String>, limit: usize) -> (Vec<SessionRow>, HashSet<PathBuf>) {
    // All of them, newest first: only as many tails are read as it takes to fill `limit` visible rows
    let candidates = sessions::recent_transcripts(profiles, usize::MAX);
    // Skipped transcripts stay in `paths` too: their cached tail is what tells they are headless
    let mut paths = HashSet::new();
    let mut rows = Vec::new();
    for r in candidates.into_iter().filter(|r| !live_ids.contains(&r.session_id)) {
        if rows.len() == limit {
            break;
        }
        let stats = state.tail(&r.path);
        paths.insert(r.path);
        if sessions::is_headless(&stats.entrypoint) {
            continue;
        }
        let topic = state.topics.cached(&r.session_id, &stats);
        rows.push(SessionRow { topic, ..row(&stats, r.session_id, r.account, None, None) });
    }
    (rows, paths)
}

/// Beendete Sessions einer anderen Machine aus ihren Anfang-und-Ende-Spiegeln. Was noch nicht
/// gespiegelt ist, fehlt kurz und kommt im nächsten Takt dazu.
fn remote_recent_rows(state: &AppState, r: &remote::Remote, view: &remote::View, limit: usize) -> (Vec<SessionRow>, HashSet<PathBuf>) {
    let live: HashSet<&str> = view.live.iter().map(|l| l.session_id.as_str()).collect();
    let mut paths = HashSet::new();
    let mut rows = Vec::new();
    for x in view.recent.iter().filter(|x| !live.contains(x.session_id.as_str())) {
        let path = r.tail_path(&x.session_id);
        if rows.len() == limit || !path.is_file() {
            continue;
        }
        let stats = state.tail(&path);
        paths.insert(path);
        if sessions::is_headless(&stats.entrypoint) {
            continue;
        }
        let topic = state.topics.cached(&x.session_id, &stats);
        rows.push(SessionRow { topic, ..row(&stats, x.session_id.clone(), x.account.clone(), None, None) });
    }
    (rows, paths)
}

fn local_summary() -> MachineSummary {
    let os = if cfg!(windows) { "windows" } else if cfg!(target_os = "macos") { "macos" } else { "linux" };
    MachineSummary {
        id: LOCAL_MACHINE.into(),
        label: match os {
            "macos" => "Dieser Mac",
            "windows" => "Dieser PC",
            _ => "Dieser Rechner",
        }
        .into(),
        host: computer_name().to_string(),
        os: os.into(),
        local: true,
        connecting: false,
        connected: true,
        error: None,
        live: 0,
        approval: 0,
        busy: 0,
        waiting: 0,
    }
}

fn remote_summary(r: &remote::Remote, view: &remote::View) -> MachineSummary {
    MachineSummary {
        id: r.id.clone(),
        label: r.label.clone(),
        host: r.target().to_string(),
        os: view.os.clone(),
        local: false,
        connecting: view.connecting,
        connected: view.connected,
        error: view.error.clone(),
        live: 0,
        approval: 0,
        busy: 0,
        waiting: 0,
    }
}

/// Name dieses Rechners, wie ihn das System zeigt („MacBook Pro von Jonas“)
fn computer_name() -> &'static str {
    static NAME: OnceLock<String> = OnceLock::new();
    NAME.get_or_init(|| {
        let from_env = std::env::var("COMPUTERNAME").or_else(|_| std::env::var("HOSTNAME")).ok();
        let mac = || sessions::run_quiet(Path::new("scutil"), &["--get", "ComputerName"]).map(|s| s.trim().to_string());
        from_env.or_else(mac).unwrap_or_default()
    })
}

#[tauri::command]
async fn session_detail(session_id: String, machine: Option<String>, state: tauri::State<'_, AppState>) -> Result<Detail, String> {
    if let Some(r) = state.remote(machine.as_deref()) {
        return remote_detail(&state, &r, session_id);
    }
    let profiles = state.profiles();
    let all_live = sessions::live_sessions(&profiles);
    // All live PIDs, not just this one: herdr's cache asks again for every pane whose PID is not
    // in the set, one process per pane on each 2 s poll of the detail view.
    let mut places = state.herdr_places(&all_live);
    let live = all_live.into_iter().find(|s| s.session_id == session_id);
    let herdr = live.as_ref().and_then(|l| places.remove(&l.pid));
    let found = sessions::find_transcript_any(&profiles, &session_id);
    let account = live.as_ref().map(|l| l.account.clone()).or_else(|| found.as_ref().map(|f| f.1.clone())).unwrap_or_default();
    let mut stats = state.full(&session_id, || found.map(|f| f.0), Stats::clone)?;
    let last_t = stats.last_t;
    settle_agents(&mut stats.agents, live.as_ref(), last_t);
    let status = status(live.as_ref(), herdr.as_ref(), &stats);
    let topic = state.topics.cached(&session_id, &stats);
    let title_pending = live.is_some() && title_pending(&stats, &topic, &state.topics, &session_id);
    let background = background_running(&stats, live.as_ref());
    Ok(Detail { session_id, live, status, account, herdr, topic, title_pending, background, stats })
}

/// Detail einer Session auf einer anderen Machine. Ist sie beendet, schickt die Machine ihr Transkript
/// erst jetzt vollständig; bis es da ist, füllt sich die Ansicht mit jedem Abruf weiter.
fn remote_detail(state: &AppState, r: &remote::Remote, session_id: String) -> Result<Detail, String> {
    let view = r.view();
    let live = view.live.iter().find(|l| l.session_id == session_id).cloned();
    if live.is_none() {
        r.want(&session_id);
    }
    let herdr = view.places.get(&session_id).cloned();
    let account = live
        .as_ref()
        .map(|l| l.account.clone())
        .or_else(|| view.recent.iter().find(|x| x.session_id == session_id).map(|x| x.account.clone()))
        .unwrap_or_default();
    let path = r.full_path(&session_id);
    let mut stats = state.full(&session_id, || path.is_file().then_some(path.clone()), Stats::clone)?;
    let last_t = stats.last_t;
    settle_agents(&mut stats.agents, live.as_ref(), last_t);
    let status = status(live.as_ref(), herdr.as_ref(), &stats);
    let topic = state.topics.cached(&session_id, &stats);
    let title_pending = live.is_some() && title_pending(&stats, &topic, &state.topics, &session_id);
    let background = background_running(&stats, live.as_ref());
    Ok(Detail { session_id, live, status, account, herdr, topic, title_pending, background, stats })
}

/// Plan quota per logged-in account. Blocking (keychain + curl), so off the async workers.
#[tauri::command]
async fn quota(app: tauri::AppHandle) -> Result<Vec<quota::AccountQuota>, String> {
    use tauri::Manager;
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        state.quota.current(&state.profiles())
    })
    .await
    .map_err(|e| e.to_string())
}

#[tauri::command]
async fn focus_herdr(tab_id: String, pane_id: String, machine: Option<String>, state: tauri::State<'_, AppState>) -> Result<(), String> {
    let remote = state.remote(machine.as_deref());
    // Zeigt herdr schon diese Machine, reicht wie lokal der Tab-Fokus auf ihrem Server. Sonst holt nur
    // herdrs eigene Tastatur den Client dorthin (herdr_follow.rs), direkt auf das Pane dieses Chats.
    if remote.is_some() && !herdr_shows(machine.as_deref()) {
        return follow(&state, machine.as_deref(), Some(&pane_id)).await;
    }
    herdr::focus_tab(remote.as_deref(), &tab_id)
}

/// The herdr client in Ghostty or WezTerm switches to the machine picked in the dashboard.
#[tauri::command]
async fn follow_in_herdr(machine: String, state: tauri::State<'_, AppState>) -> Result<(), String> {
    if herdr_shows(Some(&machine)) {
        return Ok(());
    }
    follow(&state, Some(&machine), None).await
}

/// Steht der herdr-Client schon auf dieser Machine? Ohne Auskunft von herdr: nein, dann wird getippt.
fn herdr_shows(machine: Option<&str>) -> bool {
    let profile = machine.filter(|m| *m != LOCAL_MACHINE).map(str::to_string);
    herdr_follow::selected_profile() == Some(profile)
}

/// Schickt herdr zur Machine bzw. zum Pane und hält jeden Versuch in `herdr-follow.log` im App-Cache
/// fest: Ob die Tasten ankommen, sieht man sonst nur am herdr-Fenster.
async fn follow(state: &AppState, machine: Option<&str>, pane_id: Option<&str>) -> Result<(), String> {
    let target = navigator_target(state, machine, pane_id);
    let what = format!("machine={} pane={}", machine.unwrap_or(LOCAL_MACHINE), pane_id.unwrap_or("-"));
    let result = match target {
        Ok(target) => {
            let row = format!("row={}/{}", target.row, target.total_rows);
            let sent = tauri::async_runtime::spawn_blocking(move || herdr_follow::send(&target)).await.map_err(|e| e.to_string())?;
            sent.map(|n| format!("{row} terminals={n}")).map_err(|e| format!("{row} {e}"))
        }
        Err(e) => Err(e),
    };
    if let Some(dir) = state.cache_dir.get() {
        let line = format!("{} {what} {}\n", chrono::Local::now().format("%F %T"), match &result {
            Ok(ok) => format!("ok {ok}"),
            Err(e) => format!("error {e}"),
        });
        let _ = std::fs::create_dir_all(dir);
        let log = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("herdr-follow.log"));
        let _ = log.and_then(|mut f| std::io::Write::write_all(&mut f, line.as_bytes()));
    }
    result.map(|_| ())
}

/// Zeile im herdr-Navigator: die Machine selbst oder, mit `pane_id`, ein Pane darunter. Die Reihenfolge
/// ist die des herdr-Clients: Local, dann die gespeicherten Machines wie in `herdr machine list`.
fn navigator_target(state: &AppState, machine: Option<&str>, pane_id: Option<&str>) -> Result<herdr_follow::Target, String> {
    let profile = machine.filter(|m| *m != LOCAL_MACHINE).map(str::to_string);
    let local = herdr::local_navigator().ok_or("herdr läuft auf diesem Rechner nicht")?;
    let mut endpoints = vec![(None, local)];
    // Rows above the target must be known. A machine that has not answered yet would count as
    // none and send the keys to the wrong row; machines below the target do not matter.
    let mut target_passed = profile.is_none();
    for r in state.remotes() {
        let view = r.view();
        if view.connecting && !target_passed {
            return Err(format!("{} verbindet noch, gleich noch einmal versuchen", r.label));
        }
        target_passed |= profile.as_deref() == Some(r.id.as_str());
        endpoints.push((Some(r.id.clone()), view.navigator));
    }
    let mut offset = 0;
    let mut row = None;
    for (id, nav) in &endpoints {
        if *id == profile {
            let within = match pane_id {
                None => Some(0),
                Some(p) => nav.rows.iter().position(|r| r.as_deref() == Some(p)).map(|i| i + 1),
            };
            row = within.map(|w| offset + w);
        }
        offset += 1 + nav.rows.len();
    }
    let row = row.ok_or("herdr kennt diese Machine oder diesen Tab nicht")?;
    let workspaces = endpoints.into_iter().flat_map(|(_, nav)| nav.workspaces).collect();
    Ok(herdr_follow::Target { row, total_rows: offset, workspaces })
}

#[tauri::command]
async fn clear_herdr(pane_id: String, session_id: String, machine: Option<String>, state: tauri::State<'_, AppState>) -> Result<(), String> {
    herdr::clear_chat(state.remote(machine.as_deref()).as_deref(), &pane_id, &session_id)
}

#[tauri::command]
async fn stop_herdr(pane_id: String, machine: Option<String>, state: tauri::State<'_, AppState>) -> Result<(), String> {
    herdr::stop_agent(state.remote(machine.as_deref()).as_deref(), &pane_id)
}

/// Öffnet den Arbeitsordner einer Session im Datei-Explorer. Nur bestehende Ordner, damit aus
/// dem Pfad nie eine Datei oder ein Programm gestartet wird.
#[tauri::command]
async fn open_folder(path: String) -> Result<(), String> {
    // Explorer versteht nur Backslashes, mit "/" öffnet er stattdessen „Dokumente“
    let dir = PathBuf::from(if cfg!(windows) { path.replace('/', "\\") } else { path });
    if !dir.is_dir() {
        return Err(format!("Ordner gibt es nicht mehr: {}", dir.display()));
    }
    let opener = if cfg!(windows) { "explorer" } else if cfg!(target_os = "macos") { "open" } else { "xdg-open" };
    // Kein Blick auf den Exit-Code: explorer.exe meldet auch beim Erfolg 1
    std::process::Command::new(opener)
        .arg(&dir)
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("Explorer ließ sich nicht öffnen: {e}"))
}

/// Favicon einer Quelle als `data:`-URL; `None`, wenn die Seite keins hat. Blockiert (curl, Datei-Cache).
#[tauri::command]
async fn favicon(domain: String, app: tauri::AppHandle) -> Result<Option<String>, String> {
    use tauri::Manager;
    let cache_dir = app.path().app_cache_dir().map_err(|e| e.to_string())?;
    tauri::async_runtime::spawn_blocking(move || favicon::data_url(&cache_dir, &domain))
        .await
        .map_err(|e| e.to_string())
}

/// Öffnet eine Quelle im Standardbrowser. Nur http(s) und ohne Leerzeichen, damit aus dem
/// Transkript nie ein Programm oder eine lokale Datei gestartet wird.
#[tauri::command]
async fn open_url(url: String) -> Result<(), String> {
    let is_web = url.starts_with("https://") || url.starts_with("http://");
    if !is_web || url.chars().any(char::is_whitespace) {
        return Err(format!("Keine Web-Adresse: {url}"));
    }
    let opener = if cfg!(windows) { "explorer" } else if cfg!(target_os = "macos") { "open" } else { "xdg-open" };
    std::process::Command::new(opener)
        .arg(&url)
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("Browser ließ sich nicht öffnen: {e}"))
}

/// „Öffnen“ für Sessions ohne herdr-Tab. VS Code: `code <ordner>` holt genau das Fenster mit diesem
/// Projekt nach vorne (alle VS-Code-Fenster gehören demselben Prozess, das Fenster ließe sich sonst
/// nicht unterscheiden). Sonst das Terminal-Fenster, in dem der Claude-Prozess läuft.
#[tauri::command]
async fn open_session(pid: Option<u32>, cwd: String, entrypoint: String) -> Result<(), String> {
    if entrypoint == "claude-vscode" {
        let dir = PathBuf::from(if cfg!(windows) { cwd.replace('/', "\\") } else { cwd });
        if dir.is_dir() {
            let mut cmd = std::process::Command::new(if cfg!(windows) { "code.cmd" } else { "code" });
            cmd.arg(&dir);
            sessions::hide_console(&mut cmd);
            if cmd.spawn().is_ok() {
                return Ok(());
            }
        }
    }
    let pid = pid.ok_or("Keine Prozess-ID für diese Session")?;
    // `ps` and `open` block until LaunchServices answers, seconds for an app that is not running yet.
    tauri::async_runtime::spawn_blocking(move || window::focus_process_window(pid))
        .await
        .map_err(|e| e.to_string())?
}

/// Breite (logische px), ab der die Oberfläche in Originalgröße erscheint: drei Kartenspalten
/// brauchen 980 px Raster plus Rand und Scrollleiste. Schmalere Fenster zoomen heraus statt auf
/// zwei Spalten umzubrechen, damit das Dashboard klein neben dem Terminal dieselbe Übersicht zeigt.
const DESIGN_WIDTH: f64 = 1200.0;
/// Darunter wird die Schrift zu klein zum Lesen; dann bricht das Raster lieber um.
const MIN_ZOOM: f64 = 0.7;
/// Reference screen in logical px: larger monitors show the same layout, just larger. More columns
/// would fit on 4K, but the cards would then stay as small as on Full HD.
const REFERENCE_SCREEN: (f64, f64) = (1920.0, 1080.0);

/// By the tighter side, so an ultrawide does not zoom further than its height allows.
fn display_factor(logical_w: f64, logical_h: f64) -> f64 {
    (logical_w / REFERENCE_SCREEN.0).min(logical_h / REFERENCE_SCREEN.1).max(1.0)
}

fn monitor_factor(monitor: &tauri::Monitor) -> f64 {
    let size = monitor.size().to_logical::<f64>(monitor.scale_factor());
    display_factor(size.width, size.height)
}

/// Fits the design width into the window; the lower limit and the full size grow with the monitor.
fn zoom_for(logical_window_w: f64, display: f64) -> f64 {
    let zoom = (logical_window_w / DESIGN_WIDTH).clamp(MIN_ZOOM * display, display);
    (zoom * 100.0).round() / 100.0
}

/// Applies the zoom for the window's size and monitor. `last` holds the last zoom in percent:
/// dragging the window fires many Moved events, and WebView2 relays out on every set_zoom.
fn zoom_to_window(win: &tauri::WebviewWindow, last: &AtomicU32) {
    let (Ok(size), Ok(scale)) = (win.inner_size(), win.scale_factor()) else { return };
    // Same fallback as fit_to_monitor, so size and zoom always come from one monitor
    let monitor = win.current_monitor().ok().flatten().or_else(|| win.primary_monitor().ok().flatten());
    let display = monitor.map_or(1.0, |m| monitor_factor(&m));
    let zoom = zoom_for(size.width as f64 / scale, display);
    let percent = (zoom * 100.0).round() as u32;
    if last.swap(percent, Ordering::Relaxed) == percent {
        return;
    }
    // On failure the UI only stays unscaled; the dashboard keeps working.
    let _ = win.set_zoom(zoom);
}

/// Startgröße kompakt für den Platz neben dem Terminal: so groß, dass bei herausgezoomter
/// Oberfläche sechs Karten ohne Scrollen passen, höchstens der Arbeitsbereich bis auf einen
/// schmalen Rand, mittig. Das Fenster ist bis hierhin unsichtbar (tauri.conf.json), damit es
/// nicht erst in der Standardgröße aufblitzt.
fn fit_to_monitor(win: &tauri::WebviewWindow) {
    const MAX_W: f64 = 960.0;
    const MAX_H: f64 = 760.0;
    const MARGIN: f64 = 16.0;
    let monitor = win.current_monitor().ok().flatten().or_else(|| win.primary_monitor().ok().flatten());
    if let (Some(m), Ok(outer), Ok(inner)) = (monitor, win.outer_size(), win.inner_size()) {
        let scale = m.scale_factor();
        let display = monitor_factor(&m);
        let area = m.work_area();
        // Rahmen und Titelleiste gehören zur Außengröße, set_size setzt die Innengröße
        let frame_w = outer.width.saturating_sub(inner.width) as f64;
        let frame_h = outer.height.saturating_sub(inner.height) as f64;
        let w = (MAX_W * display * scale + frame_w).min(area.size.width as f64 - 2.0 * MARGIN * scale);
        let h = (MAX_H * display * scale + frame_h).min(area.size.height as f64 - 2.0 * MARGIN * scale);
        let x = area.position.x as f64 + (area.size.width as f64 - w) / 2.0;
        let y = area.position.y as f64 + (area.size.height as f64 - h) / 2.0;
        let _ = win.set_size(tauri::PhysicalSize::new((w - frame_w).round() as u32, (h - frame_h).round() as u32));
        let _ = win.show();
        let _ = win.set_position(tauri::PhysicalPosition::new(x.round() as i32, y.round() as i32));
    }
    let _ = win.show();
}

/// Aus Finder oder Dock gestartet erbt die App nur den launchd-PATH (`/usr/bin:/bin:…`), ohne `~/.local/bin` und
/// Homebrew. Dort liegen `claude`, `herdr` und `code`; ohne sie blieben Haiku-Titel und herdr-Zuordnung still leer.
#[cfg(target_os = "macos")]
fn extend_path_for_gui_launch() {
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|path| std::env::split_paths(&path).collect())
        .unwrap_or_default();
    let local_bin = std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/bin"));
    let extra = [local_bin, Some("/opt/homebrew/bin".into()), Some("/usr/local/bin".into())];
    for dir in extra.into_iter().flatten() {
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    if let Ok(joined) = std::env::join_paths(dirs) {
        std::env::set_var("PATH", joined);
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    // Vor dem ersten Thread: set_var ist nur sicher, solange niemand parallel die Umgebung liest.
    #[cfg(target_os = "macos")]
    extend_path_for_gui_launch();
    tauri::Builder::default()
        .setup(|app| {
            use tauri::Manager;
            if let Ok(dir) = app.path().app_cache_dir() {
                let _ = app.state::<AppState>().cache_dir.set(dir);
            }
            if let Some(win) = app.get_webview_window("main") {
                fit_to_monitor(&win);
                let last_zoom = Arc::new(AtomicU32::new(0));
                zoom_to_window(&win, &last_zoom);
                let zoomed = win.clone();
                // Moved: dragging onto another monitor changes the factor without a resize.
                win.on_window_event(move |event| {
                    if matches!(event, tauri::WindowEvent::Resized(_) | tauri::WindowEvent::Moved(_)) {
                        zoom_to_window(&zoomed, &last_zoom);
                    }
                });
            }
            Ok(())
        })
        .manage(AppState::default())
        .invoke_handler(tauri::generate_handler![overview, session_detail, quota, focus_herdr, follow_in_herdr, clear_herdr, stop_herdr, open_folder, open_session, favicon, open_url])
        .run(tauri::generate_context!())
        .expect("Agent Dashboard konnte nicht starten");
}

#[cfg(test)]
mod tests {
    use super::*;

    fn agent(id: &str, started: i64, status: &str) -> AgentRun {
        AgentRun {
            id: id.into(),
            description: String::new(),
            agent_type: "Explore".into(),
            model: String::new(),
            background: false,
            started,
            finished: None,
            status: status.into(),
        }
    }

    fn live_since(started_at: i64) -> LiveSession {
        serde_json::from_value(serde_json::json!({"sessionId": "s", "pid": 1, "startedAt": started_at})).unwrap()
    }

    #[test]
    fn card_lists_only_the_subagents_of_the_current_request() {
        let stats = Stats {
            agents: vec![
                agent("old-done", 100, "done"),
                AgentRun { finished: Some(220), ..agent("old-reported-now", 120, "failed") },
                agent("old-running", 150, "running"),
                agent("new-done", 250, "done"),
                agent("new-running", 300, "running"),
            ],
            task_started: 200,
            ..Default::default()
        };
        let ids: Vec<String> = card_agents(&stats, Some(&live_since(50))).into_iter().map(|a| a.id).collect();
        assert_eq!(ids, ["new-running", "old-running", "new-done", "old-reported-now"]);
    }

    #[test]
    fn a_running_subagent_of_a_gone_process_counts_as_stopped() {
        let mut agents = vec![agent("before-restart", 100, "running"), agent("after-restart", 300, "running")];
        settle_agents(&mut agents, Some(&live_since(200)), 900);
        assert_eq!((agents[0].status.as_str(), agents[0].finished, agents[1].status.as_str()), ("stopped", Some(200), "running"));
        // The same session still open in an older terminal: its agents live on
        let mut both = vec![agent("in-older-terminal", 100, "running")];
        settle_agents(&mut both, Some(&LiveSession { oldest_started_at: Some(50), ..live_since(200) }), 900);
        assert_eq!(both[0].status, "running");
        settle_agents(&mut agents, None, 900);
        assert_eq!((agents[1].status.as_str(), agents[1].finished), ("stopped", Some(900)));
    }

    #[test]
    fn display_factor_grows_only_above_full_hd() {
        assert_eq!(display_factor(1920.0, 1080.0), 1.0);
        assert_eq!(display_factor(1024.0, 600.0), 1.0);
        assert_eq!(display_factor(3840.0, 2160.0), 2.0);
    }

    #[test]
    fn display_factor_uses_the_tighter_side_on_ultrawide() {
        assert_eq!(display_factor(3440.0, 1440.0), 1440.0 / 1080.0);
    }

    #[test]
    fn full_hd_keeps_its_existing_zoom() {
        assert_eq!(zoom_for(1920.0, 1.0), 1.0);
        assert_eq!(zoom_for(1200.0, 1.0), 1.0);
        assert_eq!(zoom_for(960.0, 1.0), 0.8);
        assert_eq!(zoom_for(400.0, 1.0), 0.7);
    }

    #[test]
    fn four_k_scales_the_full_hd_layout_up() {
        let at_150_percent = display_factor(2560.0, 1440.0);
        assert_eq!(zoom_for(2560.0, at_150_percent), 1.33);
        assert_eq!(zoom_for(1280.0, at_150_percent), 1.07);
        assert_eq!(zoom_for(3840.0, 2.0), 2.0);
        assert_eq!(zoom_for(1920.0, 2.0), 1.6);
    }
}
