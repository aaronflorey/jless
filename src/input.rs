use std::io;

use crossterm::event::{
    self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers,
    MouseButton as CrosstermMouseButton, MouseEvent as CrosstermMouseEvent, MouseEventKind,
};

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Key {
    Backspace,
    Down,
    End,
    Esc,
    F(u8),
    Home,
    Left,
    PageDown,
    PageUp,
    Right,
    Up,
    Char(char),
    Ctrl(char),
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum MouseButton {
    Left,
    WheelDown,
    WheelUp,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum MouseEvent {
    Press(MouseButton, u16, u16),
}

pub fn get_input() -> impl Iterator<Item = io::Result<TuiEvent>> {
    std::iter::from_fn(|| loop {
        match event::read() {
            Ok(Event::Key(key_event)) => {
                if key_event.kind == KeyEventKind::Release {
                    continue;
                }

                return Some(Ok(TuiEvent::KeyEvent(map_key_event(key_event))));
            }
            Ok(Event::Mouse(mouse_event)) => {
                if let Some(mouse_event) = map_mouse_event(mouse_event) {
                    return Some(Ok(TuiEvent::MouseEvent(mouse_event)));
                }
            }
            Ok(Event::Resize(_, _)) => return Some(Ok(TuiEvent::WinChEvent)),
            Ok(other) => return Some(Ok(TuiEvent::Unknown(format!("{other:?}")))),
            Err(err) => return Some(Err(err)),
        }
    })
}

fn map_key_event(key_event: KeyEvent) -> Key {
    if key_event.modifiers.contains(KeyModifiers::CONTROL) {
        if let KeyCode::Char(ch) = key_event.code {
            return Key::Ctrl(ch);
        }
    }

    match key_event.code {
        KeyCode::Backspace => Key::Backspace,
        KeyCode::Down => Key::Down,
        KeyCode::End => Key::End,
        KeyCode::Esc => Key::Esc,
        KeyCode::F(n) => Key::F(n),
        KeyCode::Home => Key::Home,
        KeyCode::Left => Key::Left,
        KeyCode::PageDown => Key::PageDown,
        KeyCode::PageUp => Key::PageUp,
        KeyCode::Right => Key::Right,
        KeyCode::Up => Key::Up,
        KeyCode::Enter => Key::Char('\n'),
        KeyCode::Char(ch) => Key::Char(ch),
        _ => Key::Esc,
    }
}

fn map_mouse_event(mouse_event: CrosstermMouseEvent) -> Option<MouseEvent> {
    let button = match mouse_event.kind {
        MouseEventKind::Down(button) => match button {
            CrosstermMouseButton::Left => MouseButton::Left,
            CrosstermMouseButton::Right | CrosstermMouseButton::Middle => return None,
        },
        MouseEventKind::ScrollDown => MouseButton::WheelDown,
        MouseEventKind::ScrollUp => MouseButton::WheelUp,
        _ => return None,
    };

    Some(MouseEvent::Press(
        button,
        mouse_event.column.saturating_add(1),
        mouse_event.row.saturating_add(1),
    ))
}

#[derive(Debug)]
pub enum TuiEvent {
    WinChEvent,
    KeyEvent(Key),
    MouseEvent(MouseEvent),
    Unknown(String),
}
