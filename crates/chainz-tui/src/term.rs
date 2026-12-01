//! The terminal and the event loop: read keys, fold worker updates, draw.
//! This is the only module that owns the screen.

use std::io::{self, Stdout, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::mpsc::Receiver;
use std::thread::ThreadId;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use chainz_core::runtime::Runtime;
use chainz_core::store::Notice;
use chainz_core::{Chainz, LoadMode, StoreStamp};
use chainz_rpc::HealthStore;
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::crossterm::cursor::{Hide, Show};
use ratatui::crossterm::event::{self, Event};
use ratatui::crossterm::terminal::{
    BeginSynchronizedUpdate, EndSynchronizedUpdate, EnterAlternateScreen, LeaveAlternateScreen,
    disable_raw_mode, enable_raw_mode,
};
use ratatui::crossterm::{execute, queue};

use crate::app::{Action, App};
use crate::data::{self, Engine, Shared, Tuning};
use crate::model::State;
use crate::plan::Plan;
use crate::ui::theme::Theme;
use crate::ui::{self, Ctx};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use chainz_os::now_ms;

/// Opens a shell for a chain (the `e` key) and returns when it exits; an
/// error is shown in the dashboard's footer.
pub type ShellFn = Box<dyn FnMut(&str) -> std::io::Result<()>>;

/// How long to wait for a key before looking at worker updates.
const POLL: Duration = Duration::from_millis(50);
/// Redraw at least this often, so ages keep counting.
const TICK: Duration = Duration::from_secs(1);
/// And this often while a new block's pulse is showing, so it fades on
/// time.
const PULSE_TICK: Duration = Duration::from_millis(120);
/// With no key pressed for this long, heads are polled at the slowest pace
/// and endpoints are not probed until the next key: a dashboard left open
/// should cost little.
const IDLE_AFTER: Duration = Duration::from_secs(300);

/// The alternate screen in raw mode; restored on drop and on a panic of
/// the UI thread.
struct Screen {
    terminal: Terminal<CrosstermBackend<Stdout>>,
}

/// Whether the dashboard holds the terminal (raw mode, alternate screen).
static ON_SCREEN: AtomicBool = AtomicBool::new(false);

fn restore() {
    ON_SCREEN.store(false, Ordering::SeqCst);
    let _ = disable_raw_mode();
    let _ = execute!(io::stdout(), LeaveAlternateScreen, Show);
}

/// Whether a panic on `panicking` should give the terminal back: only a
/// panic of the UI thread, and only while the dashboard holds the screen.
/// A worker's panic is caught by its runtime and the UI keeps drawing;
/// restoring under it would leave it drawing on the normal screen.
fn restores_on_panic(ui: ThreadId, panicking: ThreadId, on_screen: bool) -> bool {
    panicking == ui && on_screen
}

impl Screen {
    fn enter() -> Result<Self> {
        let ui = std::thread::current().id();
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let on_screen = ON_SCREEN.load(Ordering::SeqCst);
            if restores_on_panic(ui, std::thread::current().id(), on_screen) {
                restore();
            }
            previous(info);
        }));
        Ok(Screen {
            terminal: Self::open()?,
        })
    }

    /// Take the terminal: raw mode, alternate screen, no cursor.
    ///
    /// The alternate screen starts blank and a new `Terminal` starts with
    /// empty buffers, so the first draw paints everything. (ratatui's
    /// `clear()` would ask the terminal for its cursor position and wait
    /// for the answer; nothing here needs that round trip.)
    fn open() -> Result<Terminal<CrosstermBackend<Stdout>>> {
        enable_raw_mode().context("failed to enter raw mode")?;
        ON_SCREEN.store(true, Ordering::SeqCst);
        execute!(io::stdout(), EnterAlternateScreen, Hide)?;
        Terminal::new(CrosstermBackend::new(io::stdout())).context("failed to open the terminal")
    }

    /// Take the terminal back after [`restore`].
    fn resume(&mut self) -> Result<()> {
        self.terminal = Self::open()?;
        Ok(())
    }

    fn draw(&mut self, ctx: Ctx) -> Result<()> {
        // One synchronized update per frame: no tearing on a slow terminal.
        queue!(io::stdout(), BeginSynchronizedUpdate)?;
        self.terminal.draw(|frame| ui::draw(frame, ctx))?;
        execute!(io::stdout(), EndSynchronizedUpdate)?;
        Ok(())
    }

    /// Copy through the terminal with OSC 52: works over SSH, needs no
    /// clipboard tool.
    fn copy(&mut self, text: &str) -> io::Result<()> {
        let mut out = io::stdout();
        write!(out, "\x1b]52;c;{}\x07", STANDARD.encode(text))?;
        out.flush()
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        restore();
    }
}

/// Everything the loop owns.
struct Dashboard {
    chainz: Chainz,
    /// `--reveal`.
    reveal: bool,
    /// For `e`.
    shell: ShellFn,
    shared: Arc<Shared>,
    events: Receiver<data::Event>,
    rt: tokio::runtime::Runtime,
    plan: Arc<Plan>,
    state: State,
    app: App,
    engine: Option<Engine>,
    /// The config files' stamp when `chainz` was read from them.
    loaded: StoreStamp,
}

impl Dashboard {
    /// The dashboard for `chainz`; its workers start with [`Self::run_engine`].
    fn new(
        chainz: Chainz,
        runtime: Runtime,
        store: HealthStore,
        reveal: bool,
        shell: ShellFn,
    ) -> Result<Self> {
        let plan = Arc::new(Plan::build(&chainz, reveal));
        let state = State::new(&plan, &store);
        let (sender, events) = std::sync::mpsc::channel();
        let shared = Shared::new(store, runtime, Tuning::default(), sender);
        let mut app = App::default();
        app.chain.clone_from(&chainz.config().default);
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("chainz-top")
            .enable_all()
            .build()
            .context("failed to start the async runtime")?;
        // The stamp may be a little newer than what `chainz` read; a change
        // in between is then picked up at the next reload, not now.
        let loaded = chainz.paths().stamp();
        let mut dash = Dashboard {
            engine: None,
            chainz,
            reveal,
            shell,
            shared,
            events,
            rt,
            plan,
            state,
            app,
            loaded,
        };
        // Know about a running gateway before the first frame.
        dash.shared.watch_gateway();
        dash.drain();
        Ok(dash)
    }

    /// Fold in everything the workers sent. Returns whether anything came,
    /// and whether the config files changed from what is loaded.
    fn drain(&mut self) -> (bool, bool) {
        let mut any = false;
        while let Ok(event) = self.events.try_recv() {
            any = true;
            match event {
                data::Event::Update(update) => self.state.apply(update),
                data::Event::Warning(text) => self.app.notify(text, true, now_ms()),
            }
        }
        let changed = self.shared.take_config_changed();
        // A change this dashboard made itself (`s`) is already loaded.
        (any, changed && self.chainz.paths().stamp() != self.loaded)
    }

    /// Start the workers on the current plan.
    fn run_engine(&mut self) {
        let mut engine = Engine::start(self.rt.handle(), &self.shared, &self.plan);
        engine.watch_config(self.chainz.paths().clone(), self.loaded);
        self.engine = Some(engine);
    }

    /// Hand the engine the chain to probe; it ignores a repeat.
    fn sync_focus(&self) {
        if let Some(engine) = &self.engine {
            engine.focus(self.app.focus(&self.state));
        }
    }

    /// Move the workers to the config as it is now: a running engine
    /// restarts only what changed; a stopped one starts.
    fn start(&mut self) {
        // A chain that reads from where it did keeps its source, so what its
        // workers still have queued applies; the state drops the rest.
        let mut plan = Plan::build(&self.chainz, self.reveal);
        plan.inherit(&self.plan);
        self.plan = Arc::new(plan);
        self.state = self.state.rebuilt(&self.plan, &self.shared.store());
        match &mut self.engine {
            Some(engine) => engine.replan(&self.plan),
            None => self.run_engine(),
        }
    }

    /// Re-read the config from disk and restart the workers on it.
    fn reload(&mut self) {
        self.loaded = self.chainz.paths().stamp();
        match Chainz::open_at(self.chainz.paths().clone(), LoadMode::Strict) {
            Ok(chainz) => {
                self.chainz = chainz;
                self.start();
                self.say_notices();
            }
            Err(error) => {
                let text = format!("config not reloaded: {error:#}");
                self.app.notify(text, true, now_ms());
                // Back from the shell nothing runs, and `r` and the config
                // watcher run with the engine: carry on with the config
                // loaded last rather than with nothing.
                if self.engine.is_none() {
                    self.start();
                }
            }
        }
    }

    fn set_active(&mut self, chain: &str, endpoint: &str) {
        let edited = self.chainz.transact(|tx| tx.set_active(chain, endpoint));
        match edited {
            Ok(()) => {
                self.loaded = self.chainz.paths().stamp();
                self.start();
                // The gateway watches the config too; this only makes the
                // switch immediate.
                self.shared.reload_gateway(self.rt.handle());
                let text = format!("'{chain}' now uses '{endpoint}'");
                self.app.notify(text, false, now_ms());
            }
            Err(error) => {
                let text = format!("rpc not changed: {error:#}");
                self.app.notify(text, true, now_ms());
            }
        }
        self.say_notices();
    }

    /// Show what reading or writing the config had to say (a migration, a
    /// file whose permissions could not be tightened) in the footer:
    /// nothing else would, the dashboard holds the terminal.
    fn say_notices(&mut self) {
        let notices = self.chainz.take_notices();
        if notices.is_empty() {
            return;
        }
        let warning = notices.iter().any(Notice::is_warning);
        let text: Vec<String> = notices
            .iter()
            .map(|n| n.to_string().lines().collect::<Vec<_>>().join(" "))
            .collect();
        self.app.notify(text.join(" · "), warning, now_ms());
    }

    /// Hand the terminal to a shell for `chain` and take it back.
    fn shell(&mut self, screen: &mut Screen, chain: &str) -> Result<()> {
        // Nothing polls while the dashboard is not on screen.
        self.engine = None;
        restore();
        let outcome = {
            // ^C belongs to the shell: while we wait, the signal must not
            // kill the dashboard underneath it. (A caught signal resets to
            // the default in the child; an ignored one would not.)
            let _runtime = self.rt.enter();
            let _held = [
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt()),
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::quit()),
            ];
            (self.shell)(chain)
        };
        screen.resume()?;
        // The shell may have changed the config (`chainz update <chain> --rpc …`).
        self.reload();
        match outcome {
            Ok(()) => self
                .app
                .notify(format!("back from {chain}"), false, now_ms()),
            Err(error) => self
                .app
                .notify(format!("shell failed: {error}"), true, now_ms()),
        }
        Ok(())
    }

    /// Carry out one action; false means quit.
    fn act(&mut self, screen: &mut Screen, action: Action) -> Result<bool> {
        match action {
            Action::None => {}
            Action::Quit => return Ok(false),
            Action::Refresh(what) => {
                if let Some(engine) = &self.engine {
                    engine.refresh(what);
                }
            }
            Action::SetActive { chain, endpoint } => self.set_active(&chain, &endpoint),
            Action::Shell(chain) => self.shell(screen, &chain)?,
            Action::Copy { text, what } => match screen.copy(&text) {
                Ok(()) => self.app.notify(format!("copied {what}"), false, now_ms()),
                Err(error) => self
                    .app
                    .notify(format!("copy failed: {error}"), true, now_ms()),
            },
        }
        Ok(true)
    }
}

/// Run the interactive dashboard until the user quits, or a SIGTERM or
/// SIGHUP asks it to. Returns the exit code.
pub(crate) fn run(
    mut chainz: Chainz,
    runtime: Runtime,
    store: HealthStore,
    reveal: bool,
    shell: ShellFn,
) -> Result<i32> {
    // A notice printed now would land over the screen.
    chainz.queue_notices();
    let theme = Theme::from_env();
    let mut dash = Dashboard::new(chainz, runtime, store, reveal, shell)?;
    let quit = quit_on_signals(dash.rt.handle())?;
    // First paint before any worker runs: the frame is on screen while
    // the first requests are still in flight.
    let mut screen = Screen::enter()?;
    screen.draw(Ctx::now(&dash.app, &dash.state, theme))?;
    dash.run_engine();

    let mut drawn = Instant::now();
    let mut dirty = false;
    let mut pulsed = false;
    let mut last_key = Instant::now();
    let code = 'ui: loop {
        let signal = quit.load(Ordering::SeqCst);
        if signal != 0 {
            break 'ui chainz_os::signal_exit_code(signal);
        }
        if event::poll(POLL)? {
            // Take everything that is already waiting, then draw once.
            loop {
                match event::read()? {
                    Event::Key(key) => {
                        last_key = Instant::now();
                        let action = dash.app.on_key(key, &dash.state, now_ms());
                        if !dash.act(&mut screen, action)? {
                            break 'ui 0;
                        }
                        dirty = true;
                    }
                    Event::Resize(..) => dirty = true,
                    _ => {}
                }
                if !event::poll(Duration::ZERO)? {
                    break;
                }
            }
        }
        dash.shared.set_idle(last_key.elapsed() >= IDLE_AFTER);
        let (any, reload) = dash.drain();
        dirty |= any || reload;
        if reload {
            dash.reload();
        }
        // The focus follows the tab, the selection and the chain list.
        dash.sync_focus();
        dirty |= dash.app.expire(now_ms());
        let now = now_ms();
        let pulsing = dash.state.chains.iter().any(|c| c.pulse_age(now).is_some());
        // One more frame after the last pulse ends puts the cell back.
        let tick = if pulsing || pulsed { PULSE_TICK } else { TICK };
        pulsed = pulsing;
        if dirty || drawn.elapsed() >= tick {
            screen.draw(Ctx::now(&dash.app, &dash.state, theme))?;
            drawn = Instant::now();
            dirty = false;
        }
    };
    drop(screen);
    // Do not wait for requests still in flight.
    dash.engine = None;
    dash.rt.shutdown_background();
    Ok(code)
}

/// The number of the first SIGTERM or SIGHUP received, 0 until then. The
/// event loop checks it between key polls and leaves, so the terminal is
/// restored on the way out instead of left raw on the alternate screen.
fn quit_on_signals(rt: &tokio::runtime::Handle) -> Result<Arc<AtomicI32>> {
    use tokio::signal::unix::{SignalKind, signal};
    let _runtime = rt.enter();
    let mut term = signal(SignalKind::terminate()).context("failed to watch SIGTERM")?;
    let mut hup = signal(SignalKind::hangup()).context("failed to watch SIGHUP")?;
    let quit = Arc::new(AtomicI32::new(0));
    let flag = quit.clone();
    rt.spawn(async move {
        let number = tokio::select! {
            _ = term.recv() => SignalKind::terminate().as_raw_value(),
            _ = hup.recv() => SignalKind::hangup().as_raw_value(),
        };
        flag.store(number, Ordering::SeqCst);
    });
    Ok(quit)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chainz_core::StorePaths;

    #[test]
    fn only_the_ui_thread_panicking_restores_the_terminal() {
        let ui = std::thread::current().id();
        let worker = std::thread::spawn(|| std::thread::current().id())
            .join()
            .unwrap();
        assert!(restores_on_panic(ui, ui, true));
        assert!(!restores_on_panic(ui, worker, true), "a tokio worker");
        assert!(!restores_on_panic(ui, ui, false), "already restored");
    }

    fn write_config(paths: &StorePaths, text: &str) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::create_dir_all(paths.dir()).unwrap();
        std::fs::write(paths.config(), text).unwrap();
        let private = std::fs::Permissions::from_mode(0o600);
        std::fs::set_permissions(paths.config(), private).unwrap();
    }

    #[test]
    fn a_failed_reload_with_nothing_running_restarts_the_workers() {
        let dir = crate::data::testing::short_tempdir();
        let paths = StorePaths::in_dir(dir.path().join("config"));
        write_config(&paths, "version = 2\n");
        let chainz = Chainz::open_at(paths.clone(), LoadMode::Strict).unwrap();
        let store = HealthStore::load(dir.path()).unwrap();
        let runtime = Runtime::at(dir.path().join("runtime"));
        let mut dash = Dashboard::new(chainz, runtime, store, false, Box::new(|_| Ok(()))).unwrap();
        dash.run_engine();

        // `e`: the workers stop while the shell has the terminal, and the
        // shell leaves a broken config behind.
        dash.engine = None;
        write_config(&paths, "version = 2\n[chains.eth\n");
        dash.reload();
        assert!(dash.engine.is_some(), "the workers run on the old config");
        let notice = dash.app.notice.as_ref().unwrap();
        assert!(notice.error && notice.text.starts_with("config not reloaded"));
        dash.rt.shutdown_background();
    }

    #[test]
    fn what_a_reload_had_to_say_is_shown() {
        let dir = crate::data::testing::short_tempdir();
        let paths = StorePaths::in_dir(dir.path().join("config"));
        write_config(&paths, "version = 2\n");
        let chainz = Chainz::open_at(paths.clone(), LoadMode::Strict).unwrap();
        let store = HealthStore::load(dir.path()).unwrap();
        let runtime = Runtime::at(dir.path().join("runtime"));
        let mut dash = Dashboard::new(chainz, runtime, store, false, Box::new(|_| Ok(()))).unwrap();

        // The config is replaced by a v1 one: the reload migrates it.
        std::fs::remove_file(paths.config()).unwrap();
        std::fs::write(paths.dir().join("config.json"), V1_CONFIG).unwrap();
        dash.reload();
        // Its wording is chainz-core's: one line, not an error.
        let notice = dash.app.notice.as_ref().expect("a notice");
        assert!(!notice.error, "{}", notice.text);
        assert!(
            !notice.text.is_empty() && !notice.text.contains('\n'),
            "{}",
            notice.text
        );
        dash.rt.shutdown_background();
    }

    const V1_CONFIG: &str = r#"{"chains": [], "variables": {}}"#;

    #[test]
    fn sigterm_and_sighup_ask_the_loop_to_quit() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let quit = quit_on_signals(rt.handle()).unwrap();
        assert_eq!(quit.load(Ordering::SeqCst), 0);
        let pid = std::process::id().to_string();
        let sent = std::process::Command::new("kill")
            .args(["-HUP", &pid])
            .status()
            .unwrap();
        assert!(sent.success());
        rt.block_on(async {
            let deadline = Instant::now() + Duration::from_secs(10);
            while quit.load(Ordering::SeqCst) == 0 {
                assert!(Instant::now() < deadline, "no SIGHUP seen");
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        });
        assert_eq!(quit.load(Ordering::SeqCst), 1, "SIGHUP");
    }
}
