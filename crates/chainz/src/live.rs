//! Live progress on stderr while endpoints are probed: `doctor CHAIN`'s
//! race (a stopwatch bar per endpoint, stopping as each answers) and the
//! one-line spinner of `doctor`. Drawn only when stderr is a terminal,
//! and cleared before the command prints its report, so nothing of it
//! reaches a pipe, a log or the scrollback.

use std::fmt::Write;
use std::io::IsTerminal;
use std::time::Duration;

use chainz_rpc::ProbeResult;
use console::style;
use indicatif::{MultiProgress, ProgressBar, ProgressDrawTarget, ProgressState, ProgressStyle};

use crate::{ui, view};

/// How often a running bar is redrawn.
const TICK: Duration = Duration::from_millis(60);

fn attended() -> bool {
    std::io::stderr().is_terminal()
}

fn millis(elapsed: Duration) -> u32 {
    u32::try_from(elapsed.as_millis()).unwrap_or(u32::MAX)
}

/// The endpoints of one chain, racing.
pub struct Race {
    lanes: MultiProgress,
    bars: Vec<ProgressBar>,
}

impl Race {
    /// A lane per name in `endpoints`, all started now; `None` when
    /// stderr is not a terminal.
    pub fn start(endpoints: &[&str]) -> Option<Race> {
        if !attended() || endpoints.is_empty() {
            return None;
        }
        let width = endpoints
            .iter()
            .map(|name| console::measure_text_width(name))
            .max()
            .unwrap_or(0);
        let running = ProgressStyle::with_template("     {prefix}  {stopwatch}")
            .expect("a valid template")
            .with_key("stopwatch", |state: &ProgressState, out: &mut dyn Write| {
                let ms = millis(state.elapsed());
                let _ = write!(
                    out,
                    "{} {}",
                    ui::latency_bar(ms, view::BAR),
                    ui::dim(&chainz_core::fmt::latency(ms))
                );
            });
        let lanes = MultiProgress::with_draw_target(ProgressDrawTarget::stderr());
        let bars = endpoints
            .iter()
            .map(|name| {
                let bar = lanes.add(ProgressBar::new_spinner());
                bar.set_style(running.clone());
                bar.set_prefix(format!("{name:<width$}"));
                bar.enable_steady_tick(TICK);
                bar
            })
            .collect();
        Some(Race { lanes, bars })
    }

    /// The lane of endpoint `index`, for the task probing it.
    pub fn lane(&self, index: usize) -> Lane {
        Lane(self.bars[index].clone())
    }

    /// Erase the race: the ranked report takes its place.
    pub fn clear(self) {
        let _ = self.lanes.clear();
    }
}

/// One endpoint's lane.
pub struct Lane(ProgressBar);

impl Lane {
    /// Stop the stopwatch at the endpoint's answer (or failure).
    pub fn finish(&self, result: &ProbeResult) {
        let done = ProgressStyle::with_template("     {prefix}  {msg}").expect("a valid template");
        let cell = match &result.error {
            Some(error) => style(format!("✗ {}", error.class().phrase()))
                .red()
                .to_string(),
            None => {
                let ms = millis(result.latency);
                format!(
                    "{} {}",
                    ui::latency_bar(ms, view::BAR),
                    ui::Speed::of(ms).paint(&chainz_core::fmt::latency(ms))
                )
            }
        };
        self.0.set_style(done);
        self.0.finish_with_message(cell);
    }
}

/// A one-line spinner for work with no parts worth a lane each.
pub struct Spinner(ProgressBar);

impl Spinner {
    /// Start spinning; hidden when stderr is not a terminal.
    pub fn start() -> Spinner {
        let bar = if attended() {
            ProgressBar::new_spinner()
        } else {
            ProgressBar::hidden()
        };
        bar.set_style(
            ProgressStyle::with_template("{spinner:.cyan} {msg}")
                .expect("a valid template")
                .tick_strings(&["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏", " "]),
        );
        bar.enable_steady_tick(TICK);
        Spinner(bar)
    }

    /// Say what is happening now.
    pub fn say(&self, message: String) {
        self.0.set_message(message);
    }

    /// Erase the line.
    pub fn clear(self) {
        self.0.finish_and_clear();
    }
}
