//! Read-only fleet monitor. A slow SSH probe must never block keyboard input.
use super::{
    audit::display_safe,
    status::{self, ProbeResult},
};
use crossterm::{
    cursor,
    event::{self, Event, KeyCode, KeyEventKind, KeyModifiers},
    execute, queue,
    style::{Color, Print, ResetColor, SetForegroundColor},
    terminal::{self, Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen},
};
use std::{
    io::{self, IsTerminal, Write},
    time::{Duration, Instant},
};

#[derive(clap::Args, Clone)]
pub struct DashboardArgs {
    pub service: Option<String>,
    /// Only probe this SSH alias.
    #[arg(long)]
    pub host: Option<String>,
    /// Show only rows with alerts.
    #[arg(long)]
    pub alerts: bool,
    /// Read saved state without connecting to hosts.
    #[arg(long)]
    pub offline: bool,
    /// Print one plain-text snapshot and exit.
    #[arg(long)]
    pub once: bool,
    /// Seconds between refreshes.
    #[arg(long,default_value_t=10,value_parser=clap::value_parser!(u64).range(1..=86400))]
    pub interval: u64,
}

mod stream;
use stream::{LogStream, Target};

struct Row {
    target: Option<Target>,
    label: String,
    details: Vec<String>,
    alert: bool,
}

fn snapshot(args: &DashboardArgs) -> Result<Vec<Row>, String> {
    let (reports, _) = status::collect(&args.service, args.offline, args.host.as_deref())?;
    let mut rows = Vec::new();
    for report in reports {
        let service = display_safe(&report.service);
        let mixed = if report.mixed { " MIXED" } else { "" };
        if report.hosts.is_empty() {
            rows.push(Row {
                label: format!("{service}  no recorded hosts"),
                target: None,
                details: vec![],
                alert: true,
            });
        }
        for h in report.hosts {
            let health = match &h.probe {
                ProbeResult::Offline => "saved",
                ProbeResult::Running {
                    healthy: Some(false),
                } => "unhealthy",
                ProbeResult::Running {
                    healthy: Some(true),
                } => "healthy",
                ProbeResult::Running { healthy: None } => "running",
                ProbeResult::Stopped => "stopped",
                ProbeResult::NotDeployed => "missing",
                ProbeResult::Failed { .. } => "probe failed",
                ProbeResult::Unreachable(_) => "unreachable",
            };
            let field = |s: &Option<String>| display_safe(s.as_deref().unwrap_or("-"));
            let alert =
                h.pending || h.drifted || report.mixed || (!args.offline && !h.consistent());
            let flags = format!(
                "{}{}{}",
                if h.pending { " PENDING" } else { "" },
                if h.drifted { " DRIFT" } else { "" },
                mixed
            );
            let mut details = vec![
                format!("Expected   {}", field(&h.expected_image)),
                format!("Previous   {}", field(&h.previous_image)),
                format!("Target     {}    via {}", field(&h.target), h.runtime),
            ];
            if !args.offline {
                details.push(format!("Observed   {}", field(&h.actual_image)));
                details.push(format!(
                    "Caddy      {}    published {}",
                    field(&h.route),
                    h.ports.join(", ")
                ));
            }
            details.push(format!(
                "Last service update   {}",
                field(&report.deployed_at)
            ));
            rows.push(Row {
                label: format!(
                    "{health:<12}{flags}  {service} / {}  {}",
                    display_safe(&h.host),
                    field(&h.expected_image)
                ),
                target: Some(Target {
                    host: h.host,
                    service: report.service.clone(),
                    runtime: h.runtime,
                }),
                details,
                alert,
            });
        }
    }
    Ok(rows)
}

fn heading(args: &DashboardArgs, rows: &[Row]) -> String {
    format!(
        "nrg   {}   {}   {} rows   {} alerts",
        display_safe(&super::destination().unwrap_or_else(|| "default".into())),
        if args.offline { "OFFLINE" } else { "LIVE" },
        rows.len(),
        rows.iter().filter(|r| r.alert).count()
    )
}

struct Screen;
impl Drop for Screen {
    fn drop(&mut self) {
        let _ = execute!(io::stdout(), ResetColor, cursor::Show, LeaveAlternateScreen);
        let _ = terminal::disable_raw_mode();
    }
}

fn interactive(args: &DashboardArgs) -> io::Result<()> {
    terminal::enable_raw_mode()?;
    let _screen = Screen;
    let mut out = io::stdout();
    execute!(out, EnterAlternateScreen, cursor::Hide)?;
    let mut all: Vec<Row> = Vec::new();
    let mut alerts = args.alerts;
    let mut stream: Option<LogStream> = None;
    let mut log_error: Option<String> = None;
    let mut selected: usize = 0;
    let mut next = Instant::now();
    let mut task: Option<std::thread::JoinHandle<Result<Vec<Row>, String>>> = None;
    let mut error = None;
    let mut redraw = true;
    loop {
        if task.as_ref().is_some_and(|handle| handle.is_finished()) {
            let result = task
                .take()
                .unwrap()
                .join()
                .map_err(|_| io::Error::other("Refresh failed"))?;
            match result {
                Ok(data) => {
                    all = data;
                    error = None;
                }
                Err(e) => {
                    error = Some(display_safe(&e));
                    all.clear();
                }
            }
            next = Instant::now() + Duration::from_secs(args.interval);
            redraw = true;
        }
        if task.is_none() && Instant::now() >= next {
            let args = args.clone();
            task = Some(std::thread::Builder::new().spawn(move || snapshot(&args))?);
            redraw = true;
        }
        let rows: Vec<_> = all.iter().filter(|row| !alerts || row.alert).collect();
        selected = selected.min(rows.len().saturating_sub(1));
        let target = rows.get(selected).and_then(|row| row.target.as_ref());
        if stream.as_ref().is_some_and(|s| Some(&s.target) != target) {
            stream = None;
        }
        let logs = stream.as_mut().map(LogStream::poll).transpose()?;
        redraw |= logs.as_ref().is_some_and(|l| l.changed);
        if redraw {
            let (cols, height) = terminal::size()?;
            queue!(out, Clear(ClearType::All))?;
            let mut line = |y: u16, color: Color, text: &str| -> io::Result<()> {
                if y >= height {
                    return Ok(());
                }
                let text: String = text.chars().take(cols.saturating_sub(1) as usize).collect();
                queue!(
                    out,
                    cursor::MoveTo(0, y),
                    SetForegroundColor(color),
                    Print(text),
                    ResetColor
                )
            };
            let mode = if alerts { "  ALERTS ONLY" } else { "" };
            line(0, Color::Cyan, &format!("{}{mode}", heading(args, &all)))?;
            let visible = if logs.is_some() {
                1
            } else {
                usize::from(height.saturating_sub(10).max(1))
            };
            let offset = (selected + 1).saturating_sub(visible);
            for (i, row) in rows.iter().enumerate().skip(offset).take(visible) {
                let marker = if i == selected { ">" } else { " " };
                line(
                    (i - offset + 2) as u16,
                    if row.alert {
                        Color::Yellow
                    } else {
                        Color::White
                    },
                    &format!("{marker} {}", row.label),
                )?;
            }
            if let Some(view) = &logs {
                line(3, Color::Cyan, &view.status)?;
                let skip = view
                    .lines
                    .len()
                    .saturating_sub(height.saturating_sub(5) as usize);
                for (i, text) in view.lines.iter().skip(skip).enumerate() {
                    line((4 + i) as u16, Color::White, text)?;
                }
            } else if let Some(message) = &log_error {
                line(4, Color::Red, message)?;
            } else if let Some(row) = rows.get(selected) {
                for (i, detail) in row.details.iter().enumerate() {
                    line((visible + i + 3) as u16, Color::Cyan, detail)?;
                }
            } else if let Some(e) = &error {
                line(2, Color::Red, e)?;
            } else if task.is_none() {
                line(
                    2,
                    Color::White,
                    if alerts {
                        "No matching alerts"
                    } else {
                        "No matching deployments"
                    },
                )?;
            }
            let activity = if task.is_some() {
                "Refreshing..."
            } else {
                "Ready"
            };
            line(
                height.saturating_sub(1),
                Color::Green,
                &format!(
                    "↑↓ select  a alerts  {}r refresh  q quit  {activity}",
                    if args.offline { "" } else { "l logs  " }
                ),
            )?;
            out.flush()?;
            redraw = false;
        }
        if event::poll(Duration::from_millis(120))? {
            match event::read()? {
                Event::Resize(_, _) => redraw = true,
                Event::Key(key) if key.kind == KeyEventKind::Press => {
                    log_error = None;
                    match key.code {
                        KeyCode::Esc | KeyCode::Char('q') => return Ok(()),
                        KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                            return Ok(())
                        }
                        KeyCode::Char('a') => {
                            alerts = !alerts;
                            selected = 0;
                        }
                        KeyCode::Char('l') if !args.offline => {
                            if stream.take().is_none() {
                                if let Some(t) = target {
                                    match LogStream::open(t.clone()) {
                                        Ok(s) => stream = Some(s),
                                        Err(e) => log_error = Some(display_safe(&e.to_string())),
                                    }
                                }
                            }
                        }
                        KeyCode::Char('r') => next = Instant::now(),
                        KeyCode::Char('j') | KeyCode::Down => {
                            selected = (selected + 1).min(rows.len().saturating_sub(1))
                        }
                        KeyCode::Char('k') | KeyCode::Up => selected = selected.saturating_sub(1),
                        _ => continue,
                    }
                    redraw = true;
                }
                _ => {}
            }
        }
    }
}

pub fn execute(args: &DashboardArgs) -> i32 {
    let result = if args.once || !io::stdout().is_terminal() || !io::stdin().is_terminal() {
        snapshot(args).map(|mut rows| {
            if args.alerts {
                rows.retain(|row| row.alert);
            }
            println!("{}", heading(args, &rows));
            for row in rows {
                println!("{} {}", if row.alert { "!" } else { " " }, row.label);
                for detail in row.details {
                    println!("    {detail}");
                }
            }
        })
    } else {
        interactive(args).map_err(|e| e.to_string())
    };
    if let Err(e) = result {
        eprintln!("Dashboard: {}", display_safe(&e));
        return 1;
    }
    0
}
