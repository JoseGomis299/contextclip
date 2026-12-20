use std::io::{self, IsTerminal};

use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};

use crate::{Plan, hardware::Hardware};

mod terminal;

/// An installed version older than the latest published release.
#[derive(Clone, Debug)]
pub struct UpdateOffer {
    pub installed: String,
    pub available: String,
}

fn client_label(id: &str) -> String {
    match id {
        "pi" => "Pi / Gentle Shell",
        "opencode" => "OpenCode",
        "codex" => "Codex",
        "antigravity" => "Antigravity",
        "claude" => "Claude Code",
        _ => return terminal_text(id),
    }.to_owned()
}

const ACTIONS: [(&str, &str, &str); 4] = [
    ("install", "Install", "Set up Video Prompting on this PC."),
    ("update", "Update", "Install the newer release, keeping unchanged files and registrations."),
    ("check", "Check for updates", "Compare installed and latest versions without changing anything."),
    ("uninstall", "Uninstall", "Remove Video Prompting and the integrations you select."),
];
const MODELS: [(&str, &str, &str); 4] = [
    ("turbo", "Turbo (~574 MB)  Recommended", "Model only. Highest accuracy. Recommended and selected by default; uses more memory and disk than Small or Tiny."),
    ("small", "Small (~190 MB)", "Model only. Balances transcription accuracy and resource use."),
    ("tiny", "Tiny (~32 MB)", "Model only. Lowest memory use; faster but less accurate."),
    ("", "Do not install Whisper", "No Whisper runtime, model or backend will be downloaded. You can add transcription later by running this wizard again."),
];
const BACKENDS: [(&str, &str, &str); 3] = [
    ("auto", "Auto", "Select CUDA when detected; otherwise select CPU."),
    ("cpu", "CPU", "Use the CPU. No NVIDIA GPU required."),
    ("cuda", "CUDA", "Use an NVIDIA GPU. Requires a working CUDA backend."),
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Step {
    Action,
    Clients,
    Plugins,
    Capture,
    Model,
    Backend,
    Review,
}

impl Step {
    fn title(self) -> &'static str {
        match self {
            Self::Action => "Choose an action",
            Self::Clients => "AI client connections (MCP)",
            Self::Plugins => "Client plugins",
            Self::Capture => "Unattended capture",
            Self::Model => "Whisper transcription",
            Self::Backend => "Whisper processor",
            Self::Review => "Review and confirm",
        }
    }
}

struct Item<'a> {
    id: &'a str,
    selected: bool,
}

impl<'a> Item<'a> {
    fn list(ids: impl IntoIterator<Item = &'a str>, selected: &[String]) -> Vec<Self> {
        ids.into_iter()
            .map(|id| Self { id, selected: selected.iter().any(|choice| choice == id) })
            .collect()
    }

    fn selected(items: &[Self]) -> impl Iterator<Item = &str> {
        items.iter().filter(|item| item.selected).map(|item| item.id)
    }
}

struct Session<'a> {
    plan: Plan,
    clients: Vec<Item<'a>>,
    plugins: Vec<Item<'a>>,
    step: Step,
    cursors: [usize; 7],
    current_capture: bool,
    hardware_summary: String,
    cuda_note: &'static str,
    update: Option<UpdateOffer>,
}

impl<'a> Session<'a> {
    fn new(
        plan: Plan,
        available: &'a [&str],
        supported_plugins: &'a [String],
        current_capture: bool,
        hardware: &Hardware,
        update: Option<UpdateOffer>,
    ) -> Self {
        let choice = |options: &[(&str, &str, &str)], id| {
            options.iter().position(|(key, _, _)| *key == id).unwrap_or(0)
        };
        let mut plan = plan;
        if update.is_some() && plan.action == "install" { plan.action = "update".into(); }
        let mut cursors = [0; 7];
        cursors[Step::Action as usize] = choice(&ACTIONS, plan.action.as_str());
        cursors[Step::Model as usize] = choice(&MODELS, plan.model.as_deref().unwrap_or("turbo"));
        cursors[Step::Backend as usize] = choice(&BACKENDS, plan.backend.as_str());
        let ram = hardware.ram_gib.map_or_else(|| "Unknown RAM".into(), |ram| format!("{ram} GiB RAM"));
        let vram = hardware.vram_mib.filter(|&vram| vram > 0).map_or_else(
            || "CUDA VRAM not detected".into(),
            |vram| format!("{vram} MiB CUDA VRAM"),
        );
        let fit = hardware.model();
        let advice = if fit == "turbo" {
            "Recommended: turbo.".to_owned()
        } else {
            format!("Recommended: turbo (selected); lighter option for this hardware: {fit}.")
        };
        let hardware_summary = format!("{ram} / {} CPU threads / {vram}. {advice}", hardware.threads);
        Self {
            clients: Item::list(available.iter().copied(), &plan.clients),
            plugins: Item::list(supported_plugins.iter().map(String::as_str), &plan.plugins),
            plan,
            step: Step::Action,
            cursors,
            current_capture,
            hardware_summary,
            cuda_note: if hardware.cuda() {
                "An NVIDIA CUDA device was detected. Detection does not guarantee backend availability."
            } else {
                "No CUDA device with measurable VRAM was detected. Consider Auto or CPU."
            },
            update,
        }
    }

    fn setup(&self) -> bool { matches!(self.plan.action.as_str(), "install" | "update") }

    fn steps(&self) -> Vec<Step> {
        match self.plan.action.as_str() {
            "check" => vec![Step::Action, Step::Review],
            "uninstall" => vec![Step::Action, Step::Clients, Step::Plugins, Step::Review],
            _ if self.plan.model.is_none() => vec![Step::Action, Step::Clients, Step::Plugins, Step::Capture, Step::Model, Step::Review],
            _ => vec![Step::Action, Step::Clients, Step::Plugins, Step::Capture, Step::Model, Step::Backend, Step::Review],
        }
    }

    fn cursor(&self) -> usize {
        self.cursors[self.step as usize]
    }

    fn move_step(&mut self, next: bool) -> bool {
        let steps = self.steps();
        let Some(index) = steps.iter().position(|&step| step == self.step) else { return false };
        let new_index = if next { Some(index + 1) } else { index.checked_sub(1) };
        if let Some(&next_step) = new_index.and_then(|index| steps.get(index)) {
            self.step = next_step;
            if next_step == Step::Review {
                self.cursors[Step::Review as usize] = 0;
            }
            true
        } else {
            false
        }
    }

    fn move_cursor(&mut self, down: bool, review_limit: usize) -> bool {
        let limit = match self.step {
            Step::Action => ACTIONS.len() - 1,
            Step::Clients => self.clients.len().saturating_sub(1),
            Step::Plugins => self.plugins.len().saturating_sub(1),
            Step::Capture => 2,
            Step::Model => MODELS.len() - 1,
            Step::Backend => BACKENDS.len() - 1,
            Step::Review => review_limit,
        };
        let cursor = &mut self.cursors[self.step as usize];
        let old = *cursor;
        *cursor = if down { (old + 1).min(limit) } else { old.min(limit).saturating_sub(1) };
        *cursor != old
    }

    fn toggle(&mut self) -> bool {
        let index = self.cursor();
        let items = match self.step {
            Step::Clients => &mut self.clients,
            Step::Plugins => &mut self.plugins,
            _ => return false,
        };
        if let Some(item) = items.get_mut(index) {
            item.selected = !item.selected;
            true
        } else {
            false
        }
    }

    fn advance(&mut self) -> bool {
        let index = self.cursor();
        match self.step {
            Step::Action => self.plan.action = ACTIONS[index].0.into(),
            Step::Capture => self.plan.capture = [None, Some(true), Some(false)][index],
            Step::Model => self.plan.model = (!MODELS[index].0.is_empty()).then(|| MODELS[index].0.into()),
            Step::Backend => self.plan.backend = BACKENDS[index].0.into(),
            Step::Clients | Step::Plugins => {}
            Step::Review => return false,
        }
        self.move_step(true)
    }

    fn finish(mut self) -> Plan {
        self.plan.clients = Item::selected(&self.clients).map(str::to_owned).collect();
        self.plan.plugins = Item::selected(&self.plugins).map(str::to_owned).collect();
        if !self.setup() {
            self.plan.capture = None;
            self.plan.model = None;
        }
        self.plan
    }

    fn notes(&self) -> Vec<(Tone, &str)> {
        use Tone::{Normal, Warning};
        let index = self.cursor();
        match self.step {
            Step::Action => vec![(Normal, "Record your screen, annotate it and share evidence with AI assistants."), (Normal, ACTIONS[index].2)],
            Step::Clients if self.plan.action == "uninstall" => vec![(Normal, "Choose which MCP registrations to remove.")],
            Step::Clients => vec![(Normal, "Space toggles a connection. Discovered clients start selected.")],
            Step::Plugins if self.plan.action == "uninstall" => vec![(Normal, "Remove plugins separately from MCP registrations.")],
            Step::Plugins => vec![(Normal, "Plugins are optional and independent of MCP registrations.")],
            Step::Capture => vec![(Normal, "Approval is required by default when a client requests media."), (Warning, "Allowing this lets connected clients request a screenshot or recording without someone at the PC.")],
            Step::Model => vec![(Normal, &self.hardware_summary), (Normal, MODELS[index].2)],
            Step::Backend => vec![(Normal, BACKENDS[index].2), (Normal, self.cuda_note)],
            Step::Review => Vec::new(),
        }
    }

    fn choices(&self, width: usize, height: usize) -> Vec<Line> {
        let focus = self.cursor();
        let option = |index, name: &str| choice(index == focus, None, name, width);
        let list = |items: &[Item<'_>], empty| {
            if items.is_empty() {
                return vec![Line::new(Tone::Normal, fit(empty, width))];
            }
            let start = focus.saturating_sub(height / 2).min(items.len().saturating_sub(height));
            items.iter().enumerate().skip(start).take(height).map(|(index, item)| {
                choice(index == focus, Some(item.selected), &client_label(item.id), width)
            }).collect()
        };
        match self.step {
            Step::Clients => list(&self.clients, "No clients available."),
            Step::Plugins => list(&self.plugins, "No plugins available."),
            _ => {
                let keep = if self.current_capture { "Keep current setting (enabled)" } else { "Keep current setting (disabled)" };
                let labels: &[&str] = match self.step {
                    Step::Action => &ACTIONS.map(|(_, name, _)| name),
                    Step::Capture => &[keep, "Enable unattended capture", "Disable unattended capture"],
                    Step::Model => &MODELS.map(|(_, name, _)| name),
                    Step::Backend => &BACKENDS.map(|(_, name, _)| name),
                    _ => &[],
                };
                let start = focus.saturating_sub(height / 2).min(labels.len().saturating_sub(height));
                labels.iter().enumerate().skip(start).take(height).map(|(index, name)| option(index, name)).collect()
            }
        }
    }

    fn review(&self, width: usize) -> Vec<Line> {
        let mut lines = Vec::new();
        let mut row = |label: &str, value: &str, tone| {
            let text = format!("{label:<10} {value}");
            lines.extend(wrap(&text, width).map(|text| Line::new(tone, text)));
        };
        let selected = |items: &[Item<'_>]| {
            let value = Item::selected(items).map(terminal_text).collect::<Vec<_>>().join(", ");
            if value.is_empty() { "None".into() } else { value }
        };
        row("Action", ACTIONS[self.cursors[Step::Action as usize]].1, Tone::Normal);
        row("Location", &terminal_text(&self.plan.root.to_string_lossy()), Tone::Normal);
        if self.plan.action != "check" {
            row("MCP", &selected(&self.clients), Tone::Normal);
            row("Plugins", &selected(&self.plugins), Tone::Normal);
        }
        if self.setup() {
            let capture = match (self.plan.capture, self.current_capture) {
                (None, false) => "Keep disabled (no change)",
                (None, true) => "Keep enabled (no change)",
                (Some(true), false) => "Enable (currently disabled)",
                (Some(true), true) => "Enable (currently enabled)",
                (Some(false), false) => "Disable (currently disabled)",
                (Some(false), true) => "Disable (currently enabled)",
            };
            row("Capture", capture, Tone::Normal);
            match self.plan.model.as_deref() {
                None => row("Whisper", "Do not install", Tone::Normal),
                Some(model) => {
                    row("Whisper", model, Tone::Normal);
                    row("Processor", BACKENDS[self.cursors[Step::Backend as usize]].1, Tone::Normal);
                }
            }
            if self.plan.capture == Some(true) {
                row("Warning", "Connected clients can request unattended screenshots or recordings.", Tone::Warning);
            }
        }
        lines
    }

    fn frame(&self, width: u16, height: u16) -> Frame {
        let mut frame = Frame { lines: Vec::new(), footer: None, view: View::default() };
        if width < 40 || height < 10 {
            if height > 0 && width > 1 {
                let prompt = "Resize to 40 x 10 or press Esc.";
                let width = usize::from(width - 1);
                let prompt = if width >= prompt.len() { prompt } else { "Resize or Esc" };
                frame.lines.push(Line::new(Tone::Warning, fit(prompt, width)));
            }
            return frame;
        }
        // Leave the last column empty so writing the footer never wraps the terminal.
        let width = usize::from(width - 3).min(76);
        let steps = self.steps();
        let index = steps.iter().position(|&step| step == self.step).unwrap_or(0);
        let context = if self.step == Step::Action {
            "Setup"
        } else {
            ACTIONS[self.cursors[Step::Action as usize]].1
        };
        let progress = format!(
            "Step {} of {}  [{}{}]  {}",
            index + 1, steps.len(), "#".repeat(index + 1), ".".repeat(steps.len() - index - 1), context,
        );
        frame.lines = vec![
            Line::new(Tone::Accent, fit("VIDEO PROMPTING", width)),
            Line::new(Tone::Title, fit(&progress, width)),
            Line::new(Tone::Normal, ""),
            Line::new(Tone::Title, fit(self.step.title(), width)),
            Line::new(Tone::Normal, ""),
        ];
        if let Some(update) = &self.update {
            frame.lines.push(Line::new(Tone::Warning, fit(
                &format!("Update available: {} -> {}", update.installed, update.available), width,
            )));
            frame.lines.push(Line::new(Tone::Normal, ""));
        }
        let capacity = usize::from(height) - frame.lines.len() - 1;
        frame.view.active = true;
        if self.step == Step::Review {
            let review = self.review(width);
            frame.view.review_limit = review.len().saturating_sub(capacity);
            frame.lines.extend(review.into_iter().skip(self.cursor().min(frame.view.review_limit)).take(capacity));
        } else {
            let notes = self.notes().into_iter().flat_map(|(tone, note)| wrap(note, width).map(move |part| Line::new(tone, part)));
            let notes = notes.take(capacity - 2).collect::<Vec<_>>();
            let remaining = capacity - notes.len() - 1;
            frame.lines.extend(notes);
            frame.lines.push(Line::new(Tone::Normal, ""));
            frame.lines.extend(self.choices(width, remaining));
        }
        let keys = match self.step {
            Step::Review if frame.view.review_limit > 0 => ("Y confirm  |  Up/Down scroll  |  Left back  |  Esc cancel", "Y confirm | Up/Down | Left | Esc"),
            Step::Review => ("Y confirm  |  Left back  |  Esc cancel", "Y confirm | Left back | Esc cancel"),
            Step::Clients | Step::Plugins => ("Up/Down move  |  Space toggle  |  Enter next  |  Left back  |  Esc cancel", "Space toggle | Enter | Left | Esc"),
            Step::Action => ("Up/Down move  |  Enter next  |  Esc cancel", "Up/Down | Enter next | Esc cancel"),
            _ => ("Up/Down move  |  Enter next  |  Left back  |  Esc cancel", "Up/Down | Enter next | Left | Esc"),
        };
        frame.footer = Some(Line::new(Tone::Footer, if keys.0.len() <= width { keys.0 } else { keys.1 }));
        frame
    }
}

fn terminal_text(text: &str) -> String {
    // Escape control and non-ASCII characters from catalog entries and paths, so
    // untrusted text cannot alter terminal state or exceed the cell budget.
    let mut result = String::new();
    for ch in text.chars() {
        if ch.is_ascii() && !ch.is_ascii_control() {
            result.push(ch);
        } else {
            result.extend(ch.escape_default());
        }
    }
    result
}

fn fit(text: &str, width: usize) -> String {
    if text.len() <= width { text.into() } else if width >= 3 { format!("{}...", &text[..width - 3]) } else { text[..width].into() }
}

fn wrap(mut text: &str, width: usize) -> impl Iterator<Item = &str> {
    std::iter::from_fn(move || {
        if text.is_empty() {
            return None;
        }
        let end = if text.len() <= width {
            text.len()
        } else {
            text[..=width].rfind(' ').filter(|&index| index > 0).unwrap_or(width)
        };
        let (line, rest) = text.split_at(end);
        text = rest.strip_prefix(' ').unwrap_or(rest);
        Some(line)
    })
}

fn choice(focused: bool, checked: Option<bool>, name: &str, width: usize) -> Line {
    let marker = if focused { "> " } else { "  " };
    let state = match checked { Some(true) => "[x] ", Some(false) => "[ ] ", None => "" };
    Line::new(if focused { Tone::Focus } else { Tone::Normal }, fit(&format!("{marker}{state}{name}"), width))
}

#[derive(Clone, Copy)]
enum Tone { Normal, Title, Focus, Warning, Footer, Accent }

struct Line { tone: Tone, text: String }

impl Line {
    fn new(tone: Tone, text: impl Into<String>) -> Self {
        Self { tone, text: text.into() }
    }
}

#[derive(Clone, Copy, Default)]
struct View { active: bool, review_limit: usize }

struct Frame { lines: Vec<Line>, footer: Option<Line>, view: View }

#[cfg(test)]
impl Frame {
    fn text(&self) -> impl Iterator<Item = &str> {
        self.lines.iter().chain(self.footer.iter()).map(|line| line.text.as_str())
    }
}

fn run(
    mut session: Session<'_>,
    mut read: impl FnMut() -> io::Result<Event>,
    mut draw: impl FnMut(&Session<'_>) -> io::Result<View>,
) -> io::Result<Option<Plan>> {
    let mut view = draw(&session)?;
    loop {
        let redraw = match read()? {
            Event::Resize(_, _) => true,
            Event::Key(key) if key.kind != KeyEventKind::Release => {
                let pressed = key.kind == KeyEventKind::Press;
                if pressed && (key.code == KeyCode::Esc || (key.modifiers.contains(KeyModifiers::CONTROL) && matches!(key.code, KeyCode::Char('c' | 'C')))) {
                    return Ok(None);
                }
                if !view.active || key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) {
                    continue;
                }
                match key.code {
                    KeyCode::Up | KeyCode::Down => session.move_cursor(key.code == KeyCode::Down, view.review_limit),
                    KeyCode::Left | KeyCode::Backspace if pressed => session.move_step(false),
                    KeyCode::Char(' ') if pressed => session.toggle(),
                    KeyCode::Enter if pressed => session.advance(),
                    KeyCode::Char('y' | 'Y') if pressed && session.step == Step::Review => return Ok(Some(session.finish())),
                    _ => false,
                }
            }
            _ => false,
        };
        if redraw {
            view = draw(&session)?;
        }
    }
}

/// Edits an installer plan in an interactive terminal. Only explicit confirmation
/// on the review screen returns a plan; cancellation returns `Ok(None)`.
///
/// # Errors
/// Returns an error if no interactive terminal is available or terminal setup,
/// input, rendering, or restoration fails.
pub fn wizard(
    plan: Plan,
    available: &[&str],
    supported_plugins: &[String],
    current_capture: bool,
    hardware: &Hardware,
    update: Option<&UpdateOffer>,
) -> Result<Option<Plan>, String> {
    let stderr = io::stderr();
    if !io::stdin().is_terminal() || !stderr.is_terminal() {
        return Err("The setup wizard requires an interactive terminal.".into());
    }
    let mut terminal = terminal::Terminal::enter(stderr.lock())
        .map_err(|error| format!("Could not open the setup wizard: {error}"))?;
    let session = Session::new(plan, available, supported_plugins, current_capture, hardware, update.cloned());
    let result = run(session, event::read, |session| terminal.draw(session));
    let restore = terminal.restore();
    match (result, restore) {
        (Ok(plan), Ok(())) => Ok(plan),
        (Err(error), Ok(())) => Err(format!("The setup wizard stopped: {error}")),
        (Ok(_), Err(error)) => Err(format!("Could not restore the terminal: {error}")),
        (Err(error), Err(restore)) => Err(format!(
            "The setup wizard stopped: {error}; could not restore the terminal: {restore}"
        )),
    }
}

#[cfg(test)]
mod tests;
