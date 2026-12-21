//! StatusNotifierItem tray model and icon rasterization.

use ksni::menu::StandardItem;
use ksni::{Icon, MenuItem, Tray};

use crate::config::Action;
use crate::session::Phase;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrayCommand {
    Action(Action),
    Setup,
    Sources,
    AudioOnly,
    Quit,
}

pub struct ContextClipTray {
    pub phase: Phase,
    pub tooltip: String,
    pub recording: bool,
    pub audio_only: bool,
    pub last_result: Option<String>,
    pub sender: std::sync::mpsc::Sender<TrayCommand>,
}

impl Tray for ContextClipTray {
    const MENU_ON_ACTIVATE: bool = true;

    fn id(&self) -> String { "contextclip".into() }
    fn title(&self) -> String { "ContextClip".into() }
    fn tool_tip(&self) -> ksni::ToolTip {
        ksni::ToolTip { title: "ContextClip".into(), description: self.tooltip.clone(), ..Default::default() }
    }
    fn icon_pixmap(&self) -> Vec<Icon> { vec![icon(self.phase)] }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        let send = |command| {
            let sender = self.sender.clone();
            move |_: &mut Self| { let _ = sender.send(command); }
        };
        let mut items = vec![
            MenuItem::Standard(StandardItem {
                label: if self.recording { "Stop recording".into() } else { "Start recording now".into() },
                activate: Box::new(send(TrayCommand::Action(Action::StartStop))), ..Default::default()
            }),
            MenuItem::Standard(StandardItem {
                label: "Capture setup…".into(), enabled: !self.recording,
                activate: Box::new(send(TrayCommand::Setup)), ..Default::default()
            }),
            MenuItem::Standard(StandardItem {
                label: "Choose source…".into(), enabled: !self.recording,
                activate: Box::new(send(TrayCommand::Sources)), ..Default::default()
            }),
            MenuItem::Standard(StandardItem {
                label: "Record audio only…".into(), enabled: !self.recording,
                activate: Box::new(send(TrayCommand::AudioOnly)), ..Default::default()
            }),
            MenuItem::Standard(StandardItem {
                label: if self.phase == Phase::Paused { "Resume".into() } else { "Pause".into() },
                enabled: self.recording, activate: Box::new(send(TrayCommand::Action(Action::PauseResume))), ..Default::default()
            }),
            MenuItem::Standard(StandardItem {
                label: "Screenshot".into(), enabled: self.recording && self.phase == Phase::Recording && !self.audio_only,
                activate: Box::new(send(TrayCommand::Action(Action::Screenshot))), ..Default::default()
            }),
            MenuItem::Standard(StandardItem {
                label: "Freeze / close drawing canvas".into(), enabled: self.recording && !self.audio_only,
                activate: Box::new(send(TrayCommand::Action(Action::FreezeCanvas))), ..Default::default()
            }),
            MenuItem::Separator,
        ];
        if let Some(result) = &self.last_result {
            items.push(MenuItem::Standard(StandardItem { label: format!("Last recording: {result}"), enabled: false, ..Default::default() }));
        }
        items.push(MenuItem::Standard(StandardItem {
            label: "Quit".into(), activate: Box::new(send(TrayCommand::Quit)), ..Default::default()
        }));
        items
    }
}

pub fn spawn(phase: Phase, tooltip: String, sender: std::sync::mpsc::Sender<TrayCommand>) -> Result<ksni::blocking::Handle<ContextClipTray>, ksni::Error> {
    ksni::blocking::TrayMethods::spawn(ContextClipTray {
        phase, tooltip, recording: false, audio_only: false, last_result: None, sender,
    })
}

/// 22×22 network-byte-order ARGB, as required by StatusNotifierItem.
pub fn icon(phase: Phase) -> Icon {
    let mut data = vec![0; 22 * 22 * 4];
    for y in 0..22_i32 {
        for x in 0..22_i32 {
            let dx = x as f32 - 10.5;
            let dy = y as f32 - 10.5;
            let distance = dx * dx + dy * dy;
            if distance > 10.0 * 10.0 {
                continue;
            }
            let rgb = match phase {
                Phase::Paused => [245, 158, 11],
                Phase::Recording if (8..14).contains(&x) && (8..14).contains(&y) => [255, 255, 255],
                Phase::Idle | Phase::Recording if distance <= 7.0 * 7.0 => [239, 68, 68],
                Phase::Idle | Phase::Recording => [38, 38, 38],
            };
            let index = (y as usize * 22 + x as usize) * 4;
            data[index..index + 4].copy_from_slice(&[255, rgb[0], rgb[1], rgb[2]]);
        }
    }
    Icon { width: 22, height: 22, data }
}
