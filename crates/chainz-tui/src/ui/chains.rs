//! Tab 1: every chain at a glance.

use chainz_core::fmt::{self as core_fmt, Spark};
use chainz_core::style;
use ratatui::style::Style;
use ratatui::text::{Line, Span};

use super::grid::{Cell, Col, Grid};
use super::theme::Theme;
use super::{Body, Content, Ctx};
use crate::app::ScrollSlot;
use crate::fmt;
use crate::model::{Status, StatusKind};
use crate::view::{self, ChainRow};

/// The colour of a status, in its cell and in the tally.
fn kind_style(kind: StatusKind, t: Theme) -> Style {
    match kind {
        StatusKind::Ok => t.ok(),
        StatusKind::Lag => t.lag(),
        StatusKind::Slow => t.warn(),
        StatusKind::Down => t.bad(),
        StatusKind::Pending => t.faint(),
    }
}

pub(super) fn status_cell(status: Status, t: Theme) -> Cell {
    let word = status.word();
    let text = match status {
        Status::Pending => "…".to_string(),
        Status::Lag(n) => format!("{word} {}", core_fmt::group(n)),
        Status::Down(class) => format!("{word} {class}"),
        Status::Ok | Status::Slow => word.to_string(),
    };
    Cell::new(text, kind_style(status.kind(), t))
}

fn spark_cell(samples: &[Option<u32>], t: Theme) -> Cell {
    core_fmt::sparkline(samples, style::SPARK_WIDTH)
        .into_iter()
        .fold(Cell::new("", Style::new()), |cell, spark| match spark {
            // Left blank on purpose; `ls` draws `style::UNSEEN` here.
            Spark::Unseen => cell.then(" ", Style::new()),
            Spark::Bar(bar, _) => cell.then(bar.to_string(), t.accent()),
            Spark::Failed => cell.then(style::FAILED, t.bad()),
        })
}

fn row(r: &ChainRow, t: Theme) -> Vec<Cell> {
    let chain = r.chain;
    let blank = || Cell::new("–", t.faint());
    // A head that could not be refreshed is shown, but visibly stale.
    let live = if chain.fault.is_some() {
        t.dim()
    } else {
        t.text()
    };
    let head = chain.head.as_ref();
    let samples: Vec<Option<u32>> = chain.samples.iter().copied().collect();
    // A block that just landed pulses in the chain's colour.
    let head_style = match r.pulse_age_ms {
        Some(age) if t.colored() => t.pulse(chain.info.id, age),
        _ => live,
    };
    let name = if t.colored() {
        Cell::new(format!("{} ", style::MARK), t.chain(chain.info.id))
            .then(chain.info.name.clone(), t.text())
    } else {
        Cell::new(chain.info.name.clone(), t.text())
    };
    vec![
        name,
        Cell::new(chain.info.id.to_string(), t.dim()),
        match head {
            Some(h) => Cell::new(core_fmt::group(h.number), head_style),
            None if chain.fault.is_some() => blank(),
            None => Cell::new("…", t.faint()),
        },
        r.block_age_secs.map_or_else(blank, |age| {
            let style = match r.status {
                Status::Lag(_) => t.lag(),
                Status::Down(_) => t.dim(),
                _ => t.text(),
            };
            Cell::new(core_fmt::age(age), style)
        }),
        r.block_time_secs
            .map_or_else(blank, |secs| Cell::new(fmt::block_time(secs), t.dim())),
        r.base_fee_gwei().map_or_else(blank, |gwei| {
            Cell::new(fmt::gwei(gwei), live).then(" gwei", t.faint())
        }),
        Cell::new(r.rpc, t.text()),
        r.p50_ms.map_or_else(blank, |ms| {
            let style = if r.status == Status::Slow {
                t.warn()
            } else {
                t.text()
            };
            Cell::new(core_fmt::latency(ms), style)
        }),
        spark_cell(&samples, t),
        status_cell(r.status, t),
    ]
}

/// The Chains tab: a tally and one row per visible chain.
pub(crate) fn body(ctx: Ctx) -> Body {
    let t = ctx.theme;
    if ctx.state.chains.is_empty() {
        return Body {
            context: None,
            content: Content::Message(vec![
                Line::styled("No chains configured yet.", t.text()),
                Line::raw(""),
                Line::from(vec![
                    Span::styled("Add one with  ", t.dim()),
                    Span::styled("chainz add base", t.accent()),
                ]),
            ]),
        };
    }
    let visible = ctx.app.visible(ctx.state);
    let rows = view::chain_rows(ctx.state, visible.iter().copied(), ctx.now_ms);

    let mut parts = vec![vec![Span::styled(
        chainz_core::fmt::count(ctx.state.chains.len(), "chain"),
        t.dim(),
    )]];
    for kind in StatusKind::ALL {
        let n = rows.iter().filter(|r| r.status.kind() == kind).count();
        if n > 0 {
            let tally = format!("{n} {}", kind.word());
            parts.push(vec![Span::styled(tally, kind_style(kind, t))]);
        }
    }
    if !ctx.app.filter.is_empty() {
        parts.push(vec![
            Span::styled("filter ", t.dim()),
            Span::styled(format!("/{}", ctx.app.filter), t.accent()),
            Span::styled(format!(" ({} shown)", visible.len()), t.dim()),
        ]);
    }
    if visible.is_empty() {
        return Body {
            context: Some(parts),
            content: Content::Message(vec![Line::styled(
                format!("No chain matches /{}", ctx.app.filter),
                t.dim(),
            )]),
        };
    }
    let mut grid = Grid::new(vec![
        Col::new("CHAIN").max(16),
        Col::new("ID").drop(6),
        Col::new("HEAD").right(),
        Col::new("AGE").right().drop(1),
        Col::new("BLOCK").right().drop(5),
        Col::new("BASE FEE").right().drop(4),
        Col::new("RPC").max(14).drop(2),
        Col::new("P50").right().drop(3),
        Col::new("HEALTH").drop(7),
        Col::new("STATUS").max(20),
    ]);
    grid.rows = rows.iter().map(|r| row(r, t)).collect();
    Body {
        context: Some(parts),
        content: Content::Table {
            grid,
            selected: Some(ctx.app.chain_index(ctx.state)),
            scroll: ScrollSlot::Chains,
        },
    }
}
