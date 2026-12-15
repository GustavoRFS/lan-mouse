use std::pin::Pin;

use futures::{StreamExt, stream::SelectAll};
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio::task::spawn_local;
use waterkit_hotkey::{GlobalHotkey, Hotkey, Key, Modifiers, NamedKey};

#[derive(Clone, Debug)]
pub(crate) enum HotkeyAction {
    Next,
    Client(u64),
    RegistrationFailed {
        shortcut: String,
        description: String,
        error: String,
    },
}

#[derive(Clone, Debug)]
pub(crate) struct HotkeyBinding {
    pub shortcut: String,
    pub description: String,
    pub action: HotkeyAction,
}

pub(crate) struct HotkeyManager {
    binding_tx: UnboundedSender<Vec<HotkeyBinding>>,
    action_rx: UnboundedReceiver<HotkeyAction>,
}

type ActionStream = Pin<Box<dyn futures::Stream<Item = HotkeyAction> + Send>>;

impl HotkeyManager {
    pub(crate) fn new() -> Self {
        let (binding_tx, mut binding_rx) = mpsc::unbounded_channel::<Vec<HotkeyBinding>>();
        let (action_tx, action_rx) = mpsc::unbounded_channel();

        spawn_local(async move {
            let mut registrations = Vec::<GlobalHotkey>::new();
            let mut streams = SelectAll::<ActionStream>::new();

            loop {
                tokio::select! {
                    bindings = binding_rx.recv() => {
                        let Some(bindings) = bindings else { break };
                        streams = SelectAll::new();
                        registrations.clear();

                        for binding in bindings {
                            let Some(hotkey) = parse_shortcut(&binding.shortcut)
                                .map(|hotkey| {
                                    hotkey
                                        .with_description(binding.description.clone())
                                        .with_app_id("de.feschber.LanMouse")
                                })
                            else {
                                log::warn!("invalid global shortcut {:?} for {}", binding.shortcut, binding.description);
                                continue;
                            };

                            match GlobalHotkey::new(hotkey).await {
                                Ok(registration) => {
                                    let action = binding.action;
                                    streams.push(Box::pin(
                                        registration.events().map(move |_| action.clone()),
                                    ));
                                    registrations.push(registration);
                                }
                                Err(error) => {
                                    log::warn!(
                                        "could not register global shortcut {:?} for {}: {error}",
                                        binding.shortcut,
                                        binding.description,
                                    );
                                    let _ = action_tx.send(HotkeyAction::RegistrationFailed {
                                        shortcut: binding.shortcut,
                                        description: binding.description,
                                        error: error.to_string(),
                                    });
                                }
                            }
                        }
                    }
                    action = streams.next(), if !registrations.is_empty() => {
                        if let Some(action) = action {
                            let _ = action_tx.send(action);
                        }
                    }
                }
            }
        });

        Self {
            binding_tx,
            action_rx,
        }
    }

    pub(crate) fn replace_bindings(&self, bindings: Vec<HotkeyBinding>) {
        let _ = self.binding_tx.send(bindings);
    }

    pub(crate) async fn next_action(&mut self) -> Option<HotkeyAction> {
        self.action_rx.recv().await
    }
}

fn parse_shortcut(shortcut: &str) -> Option<Hotkey> {
    let mut parts = shortcut
        .split('+')
        .map(str::trim)
        .filter(|part| !part.is_empty());
    let first = parts.next()?;
    let (mut modifiers, key) = parse_key_or_modifier(first, Modifiers::empty())?;
    let mut key = key;

    for part in parts {
        match parse_modifier(part) {
            Some(modifier) if key.is_none() => modifiers |= modifier,
            Some(_) => return None,
            None if key.is_none() => key = parse_key(part),
            None => return None,
        }
    }

    let key = key?;
    Some(Hotkey::new(key, modifiers))
}

fn parse_key_or_modifier(
    part: &str,
    modifiers: Modifiers,
) -> Option<(Modifiers, Option<HotkeyKey>)> {
    if let Some(modifier) = parse_modifier(part) {
        Some((modifiers | modifier, None))
    } else {
        Some((modifiers, Some(parse_key(part)?)))
    }
}

use waterkit_hotkey::HotkeyKey;

fn parse_modifier(part: &str) -> Option<Modifiers> {
    match part.to_ascii_lowercase().as_str() {
        "ctrl" | "control" => Some(Modifiers::CONTROL),
        "alt" | "option" => Some(Modifiers::ALT),
        "shift" => Some(Modifiers::SHIFT),
        "super" | "meta" | "win" | "logo" => Some(Modifiers::SUPER),
        _ => None,
    }
}

fn parse_key(part: &str) -> Option<HotkeyKey> {
    let upper = part.to_ascii_uppercase();
    let named = match upper.as_str() {
        "LEFT" | "ARROWLEFT" => Some(NamedKey::ArrowLeft),
        "RIGHT" | "ARROWRIGHT" => Some(NamedKey::ArrowRight),
        "UP" | "ARROWUP" => Some(NamedKey::ArrowUp),
        "DOWN" | "ARROWDOWN" => Some(NamedKey::ArrowDown),
        "ENTER" | "RETURN" => Some(NamedKey::Enter),
        "ESC" | "ESCAPE" => Some(NamedKey::Escape),
        "SPACE" => return Some(HotkeyKey::Logical(Key::Character(" ".to_owned()))),
        "TAB" => Some(NamedKey::Tab),
        "BACKSPACE" => Some(NamedKey::Backspace),
        "DELETE" | "DEL" => Some(NamedKey::Delete),
        "HOME" => Some(NamedKey::Home),
        "END" => Some(NamedKey::End),
        "PAGEUP" => Some(NamedKey::PageUp),
        "PAGEDOWN" => Some(NamedKey::PageDown),
        "INSERT" => Some(NamedKey::Insert),
        "PLUS" => return Some(HotkeyKey::Logical(Key::Character("+".to_owned()))),
        "F1" => Some(NamedKey::F1),
        "F2" => Some(NamedKey::F2),
        "F3" => Some(NamedKey::F3),
        "F4" => Some(NamedKey::F4),
        "F5" => Some(NamedKey::F5),
        "F6" => Some(NamedKey::F6),
        "F7" => Some(NamedKey::F7),
        "F8" => Some(NamedKey::F8),
        "F9" => Some(NamedKey::F9),
        "F10" => Some(NamedKey::F10),
        "F11" => Some(NamedKey::F11),
        "F12" => Some(NamedKey::F12),
        _ => None,
    };
    if let Some(named) = named {
        return Some(HotkeyKey::Logical(Key::Named(named)));
    }

    let mut characters = part.chars();
    let character = characters.next()?;
    if characters.next().is_some() {
        return None;
    }
    Some(HotkeyKey::Logical(Key::Character(
        character.to_lowercase().to_string(),
    )))
}
